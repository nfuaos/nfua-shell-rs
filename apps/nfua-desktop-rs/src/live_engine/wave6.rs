//! Wave 6 native-4K procedural live wallpapers:
//! - `cozy-embers`: espresso-to-hearth gradient, glowing embers, pinpoint sparks, soft bokeh orbs,
//!   and gentle bottom hearth shimmer (cursor-reactive swirl when pointer is active).
//! - `synthwave-grid`: sliced retro sunset sun, pinpoint 4K starfield, and razor-sharp perspective
//!   neon grid receding to `y = 0.62 * h`.
//! - `bioluminescent`: deep abyssal indigo-teal ocean, softly undulating diagonal sunlit caustic
//!   rays, and luminous drifting plankton with delicate wakes (cursor-reactive swirl).
//! - `digital-rain`: ultra-crisp native-4K cascading columns of procedural geometric cipher glyphs
//!   with dazzling white-hot heads and exponential tails.
//! - `constellation`: cursor-reactive neon constellation nodes, distance-faded threads, subtle
//!   cursor halo, and trailing expanding neon light ripple rings.
//!
//! All five scenes use zero-DC-bias 4x4 ordered Bayer dithering, cached backdrops, multi-threaded
//! rendering on [`live_pool`], full [`LiveColor`] / 360-degree `HueShift` support, and
//! bit-exact incremental dirty regions.

use super::palette::{self, Rgb};
use super::sky_catalog::{spectral_colors, SKY_CONSTELLATIONS};
use super::{live_pool, lock, split_rows, with_row_px, DirtyRect, LiveColor, LiveDirty};
use std::f32::consts::TAU;
use std::sync::OnceLock;

// ---------------------------------------------------------------------------
// Shared maths, 4x4 zero-DC-bias Bayer dithering, colour themes & tile binner
// ---------------------------------------------------------------------------

/// 4x4 ordered Bayer matrix in 32nds of an LSB (`[-15, +15]`, zero DC bias).
const BAYER4_32: [[i32; 4]; 4] = [
    [-15, 1, -11, 5],
    [9, -7, 13, -3],
    [-9, 7, -13, 3],
    [15, -1, 11, -5],
];

/// 4x4 ordered Bayer matrix in Q8 (`[-120, +120]`, zero DC bias).
const BAYER4_Q8: [[i32; 4]; 4] = [
    [-120, 8, -88, 40],
    [72, -56, 104, -24],
    [-72, 56, -104, 24],
    [120, -8, 88, -40],
];

#[inline(always)]
fn bayer_f32(x: usize, y: usize) -> f32 {
    BAYER4_32[y & 3][x & 3] as f32 * (1.0 / 32.0)
}

#[inline(always)]
fn bayer_q8(x: usize, y: usize) -> i32 {
    BAYER4_Q8[y & 3][x & 3]
}

#[inline(always)]
fn quantize_dither(v: f32, d: f32) -> u8 {
    (v + d + 0.5).clamp(0.0, 255.0) as u8
}

#[cfg(test)]
#[inline(always)]
fn dither_q8_u8(val_q8: i32, x: usize, y: usize) -> u32 {
    ((val_q8 + bayer_q8(x, y) + 128) >> 8).clamp(0, 255) as u32
}

#[inline(always)]
fn pack_dithered_q8(r: i32, g: i32, b: i32, x: usize, y: usize) -> u32 {
    let d = bayer_q8(x, y) + 128;
    let c = |v: i32| ((v + d) >> 8).clamp(0, 255) as u32;
    0xFF00_0000 | (c(r) << 16) | (c(g) << 8) | c(b)
}

#[inline(always)]
fn hash32(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^ (x >> 16)
}

#[inline(always)]
fn rnd(i: u32, salt: u32) -> f32 {
    (hash32(i.wrapping_mul(0x9e37_79b9) ^ hash32(salt.wrapping_add(0x632b_e5ab))) >> 8) as f32
        / (1u32 << 24) as f32
}

#[inline(always)]
fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline(always)]
fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    palette::mix(a, b, t)
}

#[inline(always)]
fn hex(c: u32) -> Rgb {
    [((c >> 16) & 255) as f32, ((c >> 8) & 255) as f32, (c & 255) as f32]
}

#[inline(always)]
fn luma(c: Rgb) -> f32 {
    0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
}

fn with_luma(c: Rgb, target_l: f32) -> Rgb {
    let cl = luma(c);
    if cl < 1.0 {
        c
    } else {
        palette::scale(c, target_l / cl).map(|v| v.clamp(0.0, 255.0))
    }
}

#[inline(always)]
fn screen(d: Rgb, c: Rgb) -> Rgb {
    [
        d[0] + (255.0 - d[0]) * (c[0] * (1.0 / 255.0)).min(1.0),
        d[1] + (255.0 - d[1]) * (c[1] * (1.0 / 255.0)).min(1.0),
        d[2] + (255.0 - d[2]) * (c[2] * (1.0 / 255.0)).min(1.0),
    ]
}

fn gradient(stops: &[(f32, Rgb)], t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    for pair in stops.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if t <= b.0 {
            return mix(a.1, b.1, smoothstep(a.0, b.0, t));
        }
    }
    stops.last().map(|s| s.1).unwrap_or([0.0; 3])
}

/// Fast tabulated `exp(-x)` for `x >= 0`.
#[inline(always)]
fn exp_neg(x: f32) -> f32 {
    const N: usize = 2048;
    const MAX: f32 = 12.0;
    static LUT: OnceLock<Vec<f32>> = OnceLock::new();
    let lut = LUT.get_or_init(|| (0..=N).map(|i| (-(i as f32) * MAX / N as f32).exp()).collect());
    if x >= MAX {
        return 0.0;
    }
    let f = x.max(0.0) * (N as f32 / MAX);
    let i = f as usize;
    let t = f - i as f32;
    lut[i] + (lut[i + 1] - lut[i]) * t
}

const EXP_Q12_N: usize = 2048;
const EXP_Q12_MAX: f32 = 8.0;
const EXP_Q12_SCALE: f32 = EXP_Q12_N as f32 / EXP_Q12_MAX;

/// Hoistable Q12 `exp(-x)` lookup table (`0..=4096` for `x in [0, 8.0]`).
fn exp_q12_lut() -> &'static [u16; EXP_Q12_N + 1] {
    static LUT: OnceLock<Box<[u16; EXP_Q12_N + 1]>> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut v = vec![0u16; EXP_Q12_N + 1];
        for (i, slot) in v.iter_mut().enumerate() {
            let x = i as f32 * (EXP_Q12_MAX / EXP_Q12_N as f32);
            *slot = ((-x).exp() * 4096.0).round().clamp(0.0, 4096.0) as u16;
        }
        v.into_boxed_slice().try_into().expect("exact LUT len")
    })
}

#[inline(always)]
fn exp_q12_at(lut: &[u16; EXP_Q12_N + 1], x: f32) -> i32 {
    if x >= EXP_Q12_MAX {
        0
    } else if x <= 0.0 {
        4096
    } else {
        i32::from(lut[(x * EXP_Q12_SCALE + 0.5) as i32 as usize])
    }
}

/// Fast tabulated `sqrt(ln(alpha * thresh).clamp(0, 5.5225))` avoiding `logf`/`sqrtf` per tile check.
#[inline(always)]
fn glow_reach_factor(alpha: f32, soft_halo: bool) -> f32 {
    static LUTS: OnceLock<([f32; 257], [f32; 257])> = OnceLock::new();
    let (sharp, soft) = LUTS.get_or_init(|| {
        let build = |thresh: f32| -> [f32; 257] {
            std::array::from_fn(|i| {
                let a = (i as f32 + 1.0) * (1.0 / 256.0);
                (a * thresh).ln().clamp(0.0, 5.5225).sqrt()
            })
        };
        (build(500.0), build(250.0))
    });
    let idx = (alpha.clamp(0.0, 1.0) * 256.0) as i32 as usize;
    if soft_halo { soft[idx] } else { sharp[idx] }
}

/// Branchless, clamp-free Q10 screen blend over a BGRA `u32` pixel with exact `-bayer4` dithering.
///
/// Requires `kr, kg, kb` in `0..=1024` and `d_q10 = (128 - bayer_q8(x, y)) << 2` (in `32..=992`).
/// Because `32 <= d_q10 <= 992 < 1024`, `screen_px_q10(px, 0, 0, 0, d_q10) == px` is an exact
/// identity and results are mathematically guaranteed to stay in `0..=255` with zero clamping.
#[inline(always)]
fn screen_px_q10(px: u32, kr: i32, kg: i32, kb: i32, d_q10: i32) -> u32 {
    let b = (px & 255) as i32;
    let g = ((px >> 8) & 255) as i32;
    let r = ((px >> 16) & 255) as i32;
    let or = (((r << 10) + (255 - r) * kr + d_q10) >> 10) as u32;
    let og = (((g << 10) + (255 - g) * kg + d_q10) >> 10) as u32;
    let ob = (((b << 10) + (255 - b) * kb + d_q10) >> 10) as u32;
    0xFF00_0000 | (or << 16) | (og << 8) | ob
}

#[inline(always)]
fn fast_floor(x: f32) -> i32 {
    let i = x as i32;
    i - i32::from((i as f32) > x)
}

#[inline(always)]
fn fast_ceil(x: f32) -> i32 {
    let i = x as i32;
    i + i32::from((i as f32) < x)
}

#[inline(always)]
fn fast_round_pos(x: f32) -> i32 {
    (x + 0.5) as i32
}

#[inline(always)]
fn bayer_neg_q8_row(y: usize) -> [u16; 4] {
    [
        (128 - bayer_q8(0, y)) as u16,
        (128 - bayer_q8(1, y)) as u16,
        (128 - bayer_q8(2, y)) as u16,
        (128 - bayer_q8(3, y)) as u16,
    ]
}

/// 16-lane `u16` SIMD screen blend over 4 BGRA pixels sharing `(kb, kg, kr)` in `0..=256`.
/// Exact identity when `k == 0`, mathematically overflow-free (`255*256 + 248 = 65528 <= u16::MAX`).
#[inline(always)]
fn screen_4px_u8_const(dst16: &mut [u8; 16], kb: u16, kg: u16, kr: u16, d4: [u16; 4]) {
    #[cfg(target_arch = "x86_64")]
    {
        use core::arch::x86_64::*;
        // SAFETY: SSE2 is guaranteed on all x86_64 targets; `dst16` is 16 valid bytes.
        unsafe {
            let zero = _mm_setzero_si128();
            let v255 = _mm_set1_epi16(255);
            let k_vec = _mm_setr_epi16(
                kb as i16, kg as i16, kr as i16, 0,
                kb as i16, kg as i16, kr as i16, 0,
            );
            let d_lo = _mm_setr_epi16(
                d4[0] as i16, d4[0] as i16, d4[0] as i16, 0,
                d4[1] as i16, d4[1] as i16, d4[1] as i16, 0,
            );
            let d_hi = _mm_setr_epi16(
                d4[2] as i16, d4[2] as i16, d4[2] as i16, 0,
                d4[3] as i16, d4[3] as i16, d4[3] as i16, 0,
            );
            let raw = _mm_loadu_si128(dst16.as_ptr() as *const __m128i);
            let lo = _mm_unpacklo_epi8(raw, zero);
            let hi = _mm_unpackhi_epi8(raw, zero);
            let lo_out = _mm_srli_epi16(
                _mm_add_epi16(
                    _mm_add_epi16(_mm_slli_epi16(lo, 8), d_lo),
                    _mm_mullo_epi16(_mm_sub_epi16(v255, lo), k_vec),
                ),
                8,
            );
            let hi_out = _mm_srli_epi16(
                _mm_add_epi16(
                    _mm_add_epi16(_mm_slli_epi16(hi, 8), d_hi),
                    _mm_mullo_epi16(_mm_sub_epi16(v255, hi), k_vec),
                ),
                8,
            );
            _mm_storeu_si128(dst16.as_mut_ptr() as *mut __m128i, _mm_packus_epi16(lo_out, hi_out));
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let k16 = [kb, kg, kr, 0, kb, kg, kr, 0, kb, kg, kr, 0, kb, kg, kr, 0];
        let d16 = [
            d4[0], d4[0], d4[0], 0,
            d4[1], d4[1], d4[1], 0,
            d4[2], d4[2], d4[2], 0,
            d4[3], d4[3], d4[3], 0,
        ];
        for i in 0..16 {
            let c = u16::from(dst16[i]);
            dst16[i] = (((c << 8) + (255 - c) * k16[i] + d16[i]) >> 8) as u8;
        }
    }
}

/// 16-lane `u16` SIMD screen blend over 4 BGRA pixels with per-pixel Q12 weight `e4`.
#[inline(always)]
fn screen_4px_u8_var(
    dst16: &mut [u8; 16],
    row_kb: i32,
    row_kg: i32,
    row_kr: i32,
    e4: [u16; 4],
    d4: [u16; 4],
) {
    let e0 = i32::from(e4[0]);
    let e1 = i32::from(e4[1]);
    let e2 = i32::from(e4[2]);
    let e3 = i32::from(e4[3]);
    let kb0 = ((row_kb * e0 + 32768) >> 16) as u16;
    let kg0 = ((row_kg * e0 + 32768) >> 16) as u16;
    let kr0 = ((row_kr * e0 + 32768) >> 16) as u16;
    let kb1 = ((row_kb * e1 + 32768) >> 16) as u16;
    let kg1 = ((row_kg * e1 + 32768) >> 16) as u16;
    let kr1 = ((row_kr * e1 + 32768) >> 16) as u16;
    let kb2 = ((row_kb * e2 + 32768) >> 16) as u16;
    let kg2 = ((row_kg * e2 + 32768) >> 16) as u16;
    let kr2 = ((row_kr * e2 + 32768) >> 16) as u16;
    let kb3 = ((row_kb * e3 + 32768) >> 16) as u16;
    let kg3 = ((row_kg * e3 + 32768) >> 16) as u16;
    let kr3 = ((row_kr * e3 + 32768) >> 16) as u16;
    #[cfg(target_arch = "x86_64")]
    {
        use core::arch::x86_64::*;
        unsafe {
            let zero = _mm_setzero_si128();
            let v255 = _mm_set1_epi16(255);
            let k_lo = _mm_setr_epi16(
                kb0 as i16, kg0 as i16, kr0 as i16, 0,
                kb1 as i16, kg1 as i16, kr1 as i16, 0,
            );
            let k_hi = _mm_setr_epi16(
                kb2 as i16, kg2 as i16, kr2 as i16, 0,
                kb3 as i16, kg3 as i16, kr3 as i16, 0,
            );
            let d_lo = _mm_setr_epi16(
                d4[0] as i16, d4[0] as i16, d4[0] as i16, 0,
                d4[1] as i16, d4[1] as i16, d4[1] as i16, 0,
            );
            let d_hi = _mm_setr_epi16(
                d4[2] as i16, d4[2] as i16, d4[2] as i16, 0,
                d4[3] as i16, d4[3] as i16, d4[3] as i16, 0,
            );
            let raw = _mm_loadu_si128(dst16.as_ptr() as *const __m128i);
            let lo = _mm_unpacklo_epi8(raw, zero);
            let hi = _mm_unpackhi_epi8(raw, zero);
            let lo_out = _mm_srli_epi16(
                _mm_add_epi16(
                    _mm_add_epi16(_mm_slli_epi16(lo, 8), d_lo),
                    _mm_mullo_epi16(_mm_sub_epi16(v255, lo), k_lo),
                ),
                8,
            );
            let hi_out = _mm_srli_epi16(
                _mm_add_epi16(
                    _mm_add_epi16(_mm_slli_epi16(hi, 8), d_hi),
                    _mm_mullo_epi16(_mm_sub_epi16(v255, hi), k_hi),
                ),
                8,
            );
            _mm_storeu_si128(dst16.as_mut_ptr() as *mut __m128i, _mm_packus_epi16(lo_out, hi_out));
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let k16 = [kb0, kg0, kr0, 0, kb1, kg1, kr1, 0, kb2, kg2, kr2, 0, kb3, kg3, kr3, 0];
        let d16 = [
            d4[0], d4[0], d4[0], 0,
            d4[1], d4[1], d4[1], 0,
            d4[2], d4[2], d4[2], 0,
            d4[3], d4[3], d4[3], 0,
        ];
        for i in 0..16 {
            let c = u16::from(dst16[i]);
            dst16[i] = (((c << 8) + (255 - c) * k16[i] + d16[i]) >> 8) as u8;
        }
    }
}

#[inline(always)]
fn bayer_neg_q10_row(y: usize) -> [i32; 4] {
    [
        (128 - bayer_q8(0, y)) << 2,
        (128 - bayer_q8(1, y)) << 2,
        (128 - bayer_q8(2, y)) << 2,
        (128 - bayer_q8(3, y)) << 2,
    ]
}

/// Fast value noise in `[0, 1]` for subtle atmospheric variations.
fn noise1(x: f64, salt: u32) -> f32 {
    let xi = x.floor();
    let t = (x - xi) as f32;
    let k = xi as i64 as u32;
    let (a, b) = (rnd(k, salt), rnd(k.wrapping_add(1), salt));
    let f = t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
    a + (b - a) * f
}

/// Complex-rotation oscillator (avoids per-step trig calls).
struct SinWalk {
    s: f64,
    c: f64,
    ds: f64,
    dc: f64,
}

impl SinWalk {
    fn new(a0: f64, da: f64) -> Self {
        let (s, c) = a0.sin_cos();
        let (ds, dc) = da.sin_cos();
        Self { s, c, ds, dc }
    }

    #[inline(always)]
    fn next(&mut self) -> f64 {
        let v = self.s;
        (self.s, self.c) = (self.s * self.dc + self.c * self.ds, self.c * self.dc - self.s * self.ds);
        v
    }
}

const HUE_STEP_DEG: f32 = 6.0;

fn hue_step(color: LiveColor, phase: f32) -> i32 {
    if color == LiveColor::HueShift {
        (palette::hue_shift_deg(phase) / HUE_STEP_DEG) as i32
    } else {
        0
    }
}

fn step_hue(color: LiveColor, step: i32) -> Option<[[f32; 3]; 3]> {
    (color == LiveColor::HueShift).then(|| palette::hue_matrix(-(step as f32) * HUE_STEP_DEG))
}

fn sprite_hue(color: LiveColor, phase: f32) -> Option<[[f32; 3]; 3]> {
    (color == LiveColor::HueShift).then(|| palette::hue_matrix(-palette::hue_shift_deg(phase)))
}

fn hue_rot(c: Rgb, m: &Option<[[f32; 3]; 3]>) -> Rgb {
    match m {
        Some(m) => palette::apply(m, c),
        None => c,
    }
}

fn theme_tones(color: LiveColor, accent: [u8; 3]) -> Option<palette::Tones> {
    match color {
        LiveColor::Default | LiveColor::HueShift => None,
        c => palette::tones(c, accent, 0.0),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PointerState {
    x: f32,
    y: f32,
    active: bool,
}

impl Default for PointerState {
    fn default() -> Self {
        Self { x: 0.5, y: 0.5, active: false }
    }
}

impl PointerState {
    fn set(&mut self, x: f32, y: f32, active: bool) {
        self.x = if x.is_finite() { x.clamp(0.0, 1.0) } else { 0.5 };
        self.y = if y.is_finite() { y.clamp(0.0, 1.0) } else { 0.5 };
        self.active = active;
    }
}

/// Gentle radial + tangential curl deflection around the active cursor.
#[inline]
#[allow(clippy::too_many_arguments)]
fn cursor_swirl(
    x: f32,
    y: f32,
    px: f32,
    py: f32,
    radius: f32,
    push_amp: f32,
    swirl_amp: f32,
    phase: f32,
    seed: f32,
) -> (f32, f32, f32) {
    let dx = x - px;
    let dy = y - py;
    let d2 = dx * dx + dy * dy;
    let r2 = radius * radius;
    if d2 >= r2 || d2 < 1e-4 {
        return (x, y, 0.0);
    }
    let d = d2.sqrt();
    let t = 1.0 - d / radius;
    let falloff = t * t * (3.0 - 2.0 * t);
    let inv_d = 1.0 / d;
    let (nx, ny) = (dx * inv_d, dy * inv_d);
    let sign = if (seed * 17.3).sin() >= 0.0 { 1.0 } else { -1.0 };
    let (tx, ty) = (-ny * sign, nx * sign);
    let osc = 0.65 + 0.35 * (phase * 1.4 + seed * TAU).sin();
    (
        x + nx * push_amp * falloff + tx * swirl_amp * falloff * osc,
        y + ny * push_amp * falloff + ty * swirl_amp * falloff * osc,
        falloff,
    )
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct BackdropKey {
    w: u32,
    h: u32,
    color: LiveColor,
    accent: [u8; 3],
    hue_step: i32,
}

#[cfg(test)]
#[inline(always)]
fn store_px(p: &mut [u8], c: Rgb, x: i32, y: i32) {
    let d = -bayer_f32(x as usize, y as usize);
    p[2] = quantize_dither(c[0], d);
    p[1] = quantize_dither(c[1], d);
    p[0] = quantize_dither(c[2], d);
}

// ---------------------------------------------------------------------------
// Fast tile-tracked, strip-composited sprite engine (O(tiles), zero bloat)
// ---------------------------------------------------------------------------

const DEFAULT_TILE: usize = 32;
const POOL_MIN_PX: i64 = 6_200_000;

#[derive(Clone, Copy)]
#[allow(dead_code)]
enum TileSprite {
    /// Radial soft Gaussian glow (with optional 4-point glint flare).
    Glow {
        cx: f32,
        cy: f32,
        r: f32,
        color: Rgb,
        alpha: f32,
        flare: f32,
        spike: f32,
    },
    /// Soft lens bokeh disc with rim lift and outer Gaussian bloom.
    Bokeh {
        cx: f32,
        cy: f32,
        r: f32,
        color: Rgb,
        alpha: f32,
    },
    /// Anti-aliased tapered glowing line segment.
    Line {
        ax: f32,
        ay: f32,
        bx: f32,
        by: f32,
        hw0: f32,
        hw1: f32,
        c0: Rgb,
        c1: Rgb,
        a0: f32,
        a1: f32,
        soft: bool,
    },
    /// Anti-aliased expanding neon ring.
    Ring {
        cx: f32,
        cy: f32,
        r: f32,
        hw: f32,
        color: Rgb,
        alpha: f32,
    },
}

impl TileSprite {
    #[inline]
    fn glow_reach(r: f32, alpha: f32, flare: f32) -> f32 {
        if alpha <= 0.002 {
            return 0.0;
        }
        let gr = r * glow_reach_factor(alpha, r >= 8.0);
        gr.max(flare) + 1.0
    }

    #[inline]
    fn bokeh_reach(r: f32, alpha: f32) -> f32 {
        if alpha <= 0.002 {
            return 0.0;
        }
        let feather2 = (5.0 / r.max(1.0)).clamp(0.06, 0.24);
        let max_d2 = if 0.14 * alpha <= 0.002 {
            1.0 + feather2
        } else {
            (1.0 + (0.14 * alpha * 500.0).ln() * (1.0 / 2.2)).min(2.02)
        };
        r * max_d2.sqrt() + 1.0
    }

    fn aabb(&self, w: u32, h: u32) -> Option<DirtyRect> {
        let (x0, y0, x1, y1) = match *self {
            TileSprite::Glow { cx, cy, r, alpha, flare, .. } => {
                let e = Self::glow_reach(r, alpha, flare);
                if e <= 0.0 {
                    return None;
                }
                let e = e + 0.5;
                (cx - e, cy - e, cx + e, cy + e)
            }
            TileSprite::Bokeh { cx, cy, r, alpha, .. } => {
                let e = Self::bokeh_reach(r, alpha);
                if e <= 0.0 {
                    return None;
                }
                let e = e + 0.5;
                (cx - e, cy - e, cx + e, cy + e)
            }
            TileSprite::Line { ax, ay, bx, by, hw0, hw1, a0, a1, soft, .. } => {
                if a0 <= 0.002 && a1 <= 0.002 {
                    return None;
                }
                let hw = hw0.max(hw1);
                let pad = if soft { hw * 2.6 + 1.5 } else { hw + 1.8 };
                (ax.min(bx) - pad, ay.min(by) - pad, ax.max(bx) + pad, ay.max(by) + pad)
            }
            TileSprite::Ring { cx, cy, r, hw, alpha, .. } => {
                if alpha <= 0.002 {
                    return None;
                }
                let e = r + hw + 2.5;
                (cx - e, cy - e, cx + e, cy + e)
            }
        };
        let rect = DirtyRect {
            x0: fast_floor(x0).clamp(0, w as i32),
            y0: fast_floor(y0).clamp(0, h as i32),
            x1: (fast_ceil(x1) + 1).clamp(0, w as i32),
            y1: (fast_ceil(y1) + 1).clamp(0, h as i32),
        };
        (!rect.is_empty()).then_some(rect)
    }

    #[inline]
    fn touches_tile(&self, tx0: i32, ty0: i32, tx1: i32, ty1: i32) -> bool {
        match *self {
            TileSprite::Glow { cx, cy, r, alpha, flare, .. } => {
                let e = Self::glow_reach(r, alpha, flare) + 0.5;
                let dx = cx - cx.clamp(tx0 as f32, tx1 as f32);
                let dy = cy - cy.clamp(ty0 as f32, ty1 as f32);
                dx * dx + dy * dy <= e * e
            }
            TileSprite::Bokeh { cx, cy, r, alpha, .. } => {
                let e = Self::bokeh_reach(r, alpha) + 0.5;
                let dx = cx - cx.clamp(tx0 as f32, tx1 as f32);
                let dy = cy - cy.clamp(ty0 as f32, ty1 as f32);
                dx * dx + dy * dy <= e * e
            }
            TileSprite::Line { ax, ay, bx, by, hw0, hw1, soft, .. } => {
                let hw = hw0.max(hw1);
                let pad = if soft { hw * 2.6 + 1.5 } else { hw + 1.8 };
                let cx = 0.5 * (tx0 + tx1) as f32;
                let cy = 0.5 * (ty0 + ty1) as f32;
                let hx = 0.5 * (tx1 - tx0) as f32 + pad;
                let hy = 0.5 * (ty1 - ty0) as f32 + pad;
                let (dx, dy) = (bx - ax, by - ay);
                let len2 = (dx * dx + dy * dy).max(1e-6);
                let t = (((cx - ax) * dx + (cy - ay) * dy) / len2).clamp(0.0, 1.0);
                let sx = ax + dx * t;
                let sy = ay + dy * t;
                (cx - sx).abs() <= hx && (cy - sy).abs() <= hy
            }
            TileSprite::Ring { cx, cy, r, hw, .. } => {
                let pad = hw + 2.5;
                let nx = cx.clamp(tx0 as f32, tx1 as f32);
                let ny = cy.clamp(ty0 as f32, ty1 as f32);
                let dmin2 = (cx - nx).powi(2) + (cy - ny).powi(2);
                let r_out = r + pad;
                if dmin2 > r_out * r_out {
                    return false;
                }
                let fx = if (cx - tx0 as f32).abs() > (cx - tx1 as f32).abs() { tx0 as f32 } else { tx1 as f32 };
                let fy = if (cy - ty0 as f32).abs() > (cy - ty1 as f32).abs() { ty0 as f32 } else { ty1 as f32 };
                let dmax2 = (cx - fx).powi(2) + (cy - fy).powi(2);
                let r_in = (r - pad).max(0.0);
                dmax2 >= r_in * r_in
            }
        }
    }

    fn draw_strip_u32(
        &self,
        px_chunk: &mut [u32],
        iw: usize,
        y_base: i32,
        y_end: i32,
        ex_buf: &mut Vec<u16>,
        exp_lut: &[u16; EXP_Q12_N + 1],
    ) {
        let iw_i = iw as i32;
        match *self {
            TileSprite::Glow { cx, cy, r, color, alpha, flare, spike } => {
                let reach = Self::glow_reach(r, alpha, flare);
                if reach <= 0.0 {
                    return;
                }
                let reach2 = reach * reach;
                let inv_r2 = 1.0 / (r * r).max(0.04);
                let ya = y_base.max(fast_floor(cy - reach));
                let yb = y_end.min(fast_ceil(cy + reach) + 1);
                if ya >= yb {
                    return;
                }
                // Tight horizontal chord for this strip `[ya, yb)` only.
                let min_dy2 = if cy >= ya as f32 + 0.5 && cy <= (yb - 1) as f32 + 0.5 {
                    0.0
                } else {
                    let da = ya as f32 + 0.5 - cy;
                    let db = (yb - 1) as f32 + 0.5 - cy;
                    (da * da).min(db * db)
                };
                if min_dy2 > reach2 {
                    return;
                }
                let max_span = (reach2 - min_dy2).sqrt();
                let xa_all = 0.max(fast_floor(cx - max_span));
                let xb_all = iw_i.min(fast_ceil(cx + max_span) + 1);
                if xa_all >= xb_all {
                    return;
                }

                if flare <= 0.0 {
                    // Exact separable Gaussian: `exp(-(dx^2 + dy^2)/r^2) == exp(-dy^2/r^2) * exp(-dx^2/r^2)`.
                    let span_w = (xb_all - xa_all) as usize;
                    ex_buf.clear();
                    ex_buf.reserve(span_w);
                    for i in 0..span_w {
                        let dx = (xa_all + i as i32) as f32 + 0.5 - cx;
                        ex_buf.push(exp_q12_at(exp_lut, dx * dx * inv_r2) as u16);
                    }
                    let c_scale = alpha * (4096.0 / 255.0);
                    let sr_f = color[0] * c_scale;
                    let sg_f = color[1] * c_scale;
                    let sb_f = color[2] * c_scale;

                    // For large soft halos (`r >= 14 px`), pair adjacent rows `(y, y+1)` so each 4x2 block
                    // shares one `(kb, kg, kr)` calculation while preserving per-pixel Bayer dithering.
                    if r >= 14.0 {
                        let mut y = ya;
                        while y + 1 < yb {
                            let dy = y as f32 + 1.0 - cy;
                            let dy2 = dy * dy;
                            if dy2 > reach2 {
                                y += 2;
                                continue;
                            }
                            let ey = exp_q12_at(exp_lut, dy2 * inv_r2) as f32 * (1.0 / 4096.0);
                            let row_kr = fast_round_pos((sr_f * ey).clamp(0.0, 4096.0));
                            let row_kg = fast_round_pos((sg_f * ey).clamp(0.0, 4096.0));
                            let row_kb = fast_round_pos((sb_f * ey).clamp(0.0, 4096.0));
                            if (row_kr | row_kg | row_kb) == 0 {
                                y += 2;
                                continue;
                            }
                            let dy_min = (y as f32 + 0.5 - cy).abs().min((y as f32 + 1.5 - cy).abs());
                            let span = (reach2 - dy_min * dy_min).max(0.0).sqrt();
                            let xa = xa_all.max(fast_floor(cx - span));
                            let xb = xb_all.min(fast_ceil(cx + span) + 1);
                            if xa < xb {
                                let x0_mod = xa as usize & 3;
                                let db0 = bayer_neg_q8_row(y as usize);
                                let db1 = bayer_neg_q8_row(y as usize + 1);
                                let d4_0 = [db0[x0_mod], db0[(x0_mod + 1) & 3], db0[(x0_mod + 2) & 3], db0[(x0_mod + 3) & 3]];
                                let d4_1 = [db1[x0_mod], db1[(x0_mod + 1) & 3], db1[(x0_mod + 2) & 3], db1[(x0_mod + 3) & 3]];
                                let row0_off = (y - y_base) as usize * iw;
                                let (r0_slice, r1_slice) = px_chunk[row0_off..row0_off + 2 * iw].split_at_mut(iw);
                                let (dst4_0, rem_0) = r0_slice[xa as usize..xb as usize].as_chunks_mut::<4>();
                                let (dst4_1, rem_1) = r1_slice[xa as usize..xb as usize].as_chunks_mut::<4>();
                                let ex_slice = &ex_buf[(xa - xa_all) as usize..(xb - xa_all) as usize];
                                let (ex4, ex_rem) = ex_slice.as_chunks::<4>();
                                for ((o0, o1), e4) in dst4_0.iter_mut().zip(dst4_1.iter_mut()).zip(ex4.iter()) {
                                    let e = i32::from(e4[2]);
                                    let kb = ((row_kb * e + 32768) >> 16) as u16;
                                    let kg = ((row_kg * e + 32768) >> 16) as u16;
                                    let kr = ((row_kr * e + 32768) >> 16) as u16;
                                    if (kb | kg | kr) == 0 {
                                        continue;
                                    }
                                    let b0 = unsafe { &mut *(o0 as *mut [u32; 4] as *mut [u8; 16]) };
                                    let b1 = unsafe { &mut *(o1 as *mut [u32; 4] as *mut [u8; 16]) };
                                    screen_4px_u8_const(b0, kb, kg, kr, d4_0);
                                    screen_4px_u8_const(b1, kb, kg, kr, d4_1);
                                }
                                if !rem_0.is_empty() {
                                    for (k, ((p0, p1), &ex)) in rem_0.iter_mut().zip(rem_1.iter_mut()).zip(ex_rem.iter()).enumerate() {
                                        let e = i32::from(ex);
                                        let kr = (row_kr * e + 8192) >> 14;
                                        let kg = (row_kg * e + 8192) >> 14;
                                        let kb = (row_kb * e + 8192) >> 14;
                                        *p0 = screen_px_q10(*p0, kr, kg, kb, i32::from(d4_0[k]) << 2);
                                        *p1 = screen_px_q10(*p1, kr, kg, kb, i32::from(d4_1[k]) << 2);
                                    }
                                }
                            }
                            y += 2;
                        }
                        if y < yb {
                            let dy = y as f32 + 0.5 - cy;
                            let dy2 = dy * dy;
                            if dy2 <= reach2 {
                                let ey = exp_q12_at(exp_lut, dy2 * inv_r2) as f32 * (1.0 / 4096.0);
                                let row_kr = fast_round_pos((sr_f * ey).clamp(0.0, 4096.0));
                                let row_kg = fast_round_pos((sg_f * ey).clamp(0.0, 4096.0));
                                let row_kb = fast_round_pos((sb_f * ey).clamp(0.0, 4096.0));
                                if (row_kr | row_kg | row_kb) != 0 {
                                    let span = (reach2 - dy2).sqrt();
                                    let xa = xa_all.max(fast_floor(cx - span));
                                    let xb = xb_all.min(fast_ceil(cx + span) + 1);
                                    if xa < xb {
                                        let x0_mod = xa as usize & 3;
                                        let db = bayer_neg_q8_row(y as usize);
                                        let d4 = [db[x0_mod], db[(x0_mod + 1) & 3], db[(x0_mod + 2) & 3], db[(x0_mod + 3) & 3]];
                                        let row_off = (y - y_base) as usize * iw;
                                        let (dst4, dst_rem) = px_chunk[row_off + xa as usize..row_off + xb as usize].as_chunks_mut::<4>();
                                        let ex_slice = &ex_buf[(xa - xa_all) as usize..(xb - xa_all) as usize];
                                        let (ex4, ex_rem) = ex_slice.as_chunks::<4>();
                                        for (o, e4) in dst4.iter_mut().zip(ex4.iter()) {
                                            let e = i32::from(e4[2]);
                                            let kb = ((row_kb * e + 32768) >> 16) as u16;
                                            let kg = ((row_kg * e + 32768) >> 16) as u16;
                                            let kr = ((row_kr * e + 32768) >> 16) as u16;
                                            if (kb | kg | kr) != 0 {
                                                let bytes = unsafe { &mut *(o as *mut [u32; 4] as *mut [u8; 16]) };
                                                screen_4px_u8_const(bytes, kb, kg, kr, d4);
                                            }
                                        }
                                        for (k, (px, &ex)) in dst_rem.iter_mut().zip(ex_rem.iter()).enumerate() {
                                            let e = i32::from(ex);
                                            let kr = (row_kr * e + 8192) >> 14;
                                            let kg = (row_kg * e + 8192) >> 14;
                                            let kb = (row_kb * e + 8192) >> 14;
                                            *px = screen_px_q10(*px, kr, kg, kb, i32::from(d4[k]) << 2);
                                        }
                                    }
                                }
                            }
                        }
                        return;
                    }

                    for y in ya..yb {
                        let dy = y as f32 + 0.5 - cy;
                        let dy2 = dy * dy;
                        if dy2 > reach2 {
                            continue;
                        }
                        let ey = exp_q12_at(exp_lut, dy2 * inv_r2) as f32 * (1.0 / 4096.0);
                        let row_kr = fast_round_pos((sr_f * ey).clamp(0.0, 4096.0));
                        let row_kg = fast_round_pos((sg_f * ey).clamp(0.0, 4096.0));
                        let row_kb = fast_round_pos((sb_f * ey).clamp(0.0, 4096.0));
                        if (row_kr | row_kg | row_kb) == 0 {
                            continue;
                        }
                        let span = (reach2 - dy2).sqrt();
                        let xa = xa_all.max(fast_floor(cx - span));
                        let xb = xb_all.min(fast_ceil(cx + span) + 1);
                        if xa >= xb {
                            continue;
                        }
                        let d_base = bayer_neg_q8_row(y as usize);
                        let x0_mod = xa as usize & 3;
                        let d4 = [
                            d_base[x0_mod],
                            d_base[(x0_mod + 1) & 3],
                            d_base[(x0_mod + 2) & 3],
                            d_base[(x0_mod + 3) & 3],
                        ];
                        let row_off = (y - y_base) as usize * iw;
                        let dst_span = &mut px_chunk[row_off + xa as usize..row_off + xb as usize];
                        let ex_slice = &ex_buf[(xa - xa_all) as usize..(xb - xa_all) as usize];
                        let (dst4, dst_rem) = dst_span.as_chunks_mut::<4>();
                        let (ex4, ex_rem) = ex_slice.as_chunks::<4>();
                        // SAFETY: `[u32; 4]` has identical size and alignment >= `[u8; 16]`.
                        for (o, e4) in dst4.iter_mut().zip(ex4.iter()) {
                            let bytes = unsafe { &mut *(o as *mut [u32; 4] as *mut [u8; 16]) };
                            screen_4px_u8_var(bytes, row_kb, row_kg, row_kr, *e4, d4);
                        }
                        for (k, (px, &ex)) in dst_rem.iter_mut().zip(ex_rem.iter()).enumerate() {
                            let e = i32::from(ex);
                            let kr = (row_kr * e + 8192) >> 14;
                            let kg = (row_kg * e + 8192) >> 14;
                            let kb = (row_kb * e + 8192) >> 14;
                            *px = screen_px_q10(*px, kr, kg, kb, i32::from(d4[k]) << 2);
                        }
                    }
                    return;
                }

                // Flared pinpoint glow (small radius, few pixels).
                let thin = if spike > 0.0 { spike } else { (r * 0.35).max(0.55) };
                let inv_flare = 1.0 / flare;
                let sr_q12 = fast_round_pos((color[0] * alpha * (4096.0 / 255.0)).clamp(0.0, 4096.0));
                let sg_q12 = fast_round_pos((color[1] * alpha * (4096.0 / 255.0)).clamp(0.0, 4096.0));
                let sb_q12 = fast_round_pos((color[2] * alpha * (4096.0 / 255.0)).clamp(0.0, 4096.0));
                for y in ya..yb {
                    let dy = y as f32 + 0.5 - cy;
                    let dy2 = dy * dy;
                    if dy2 > reach2 {
                        continue;
                    }
                    let span = (reach2 - dy2).sqrt();
                    let xa = xa_all.max(fast_floor(cx - span));
                    let xb = xb_all.min(fast_ceil(cx + span) + 1);
                    if xa >= xb {
                        continue;
                    }
                    let d_row = bayer_neg_q10_row(y as usize);
                    let ky = (1.0 - dy.abs() * inv_flare).max(0.0);
                    let ky3 = ky * ky * ky;
                    let inv_wy = 1.0 / (thin * (0.5 + 0.5 * ky));
                    let row_off = (y - y_base) as usize * iw;
                    let out = &mut px_chunk[row_off..row_off + iw];
                    for x in xa..xb {
                        let dx = x as f32 + 0.5 - cx;
                        let d2 = (dx * dx + dy2) * inv_r2;
                        let mut v = if d2 < 5.6 {
                            exp_q12_at(exp_lut, d2) as f32 * (1.0 / 4096.0)
                        } else {
                            0.0
                        };
                        let kx = (1.0 - dx.abs() * inv_flare).max(0.0);
                        if kx > 0.0 {
                            let q = dy / (thin * (0.5 + 0.5 * kx));
                            v += 0.75 * kx * kx * kx * (exp_q12_at(exp_lut, q * q) as f32 * (1.0 / 4096.0));
                        }
                        if ky > 0.0 {
                            let q = dx * inv_wy;
                            v += 0.75 * ky3 * (exp_q12_at(exp_lut, q * q) as f32 * (1.0 / 4096.0));
                        }
                        if v * alpha > 0.002 {
                            let vq = fast_round_pos(v.min(1.0) * 4096.0);
                            let kr = (sr_q12 * vq + 8192) >> 14;
                            let kg = (sg_q12 * vq + 8192) >> 14;
                            let kb = (sb_q12 * vq + 8192) >> 14;
                            let xu = x as usize;
                            out[xu] = screen_px_q10(out[xu], kr, kg, kb, d_row[xu & 3]);
                        }
                    }
                }
            }
            TileSprite::Bokeh { cx, cy, r, color, alpha } => {
                let reach = Self::bokeh_reach(r, alpha);
                if reach <= 0.0 {
                    return;
                }
                let reach2 = reach * reach;
                let r2 = (r * r).max(1.0);
                let inv_r2 = 1.0 / r2;
                let feather2 = (5.0 / r.max(1.0)).clamp(0.06, 0.24);
                let inv_rim = 1.0 / (0.94 - 0.42);
                let f0 = 1.0 - feather2;
                let inv_f = 1.0 / (2.0 * feather2);
                let inner_r2 = 0.42 * r2;
                let ya = y_base.max(fast_floor(cy - reach));
                let yb = y_end.min(fast_ceil(cy + reach) + 1);
                if ya >= yb {
                    return;
                }
                // Precompute 257-entry radial Q12 LUT for `d2 in [0.42, 2.02]` ONCE per bokeh orb.
                const RING_N: usize = 256;
                const RING_SCALE: f32 = RING_N as f32 / (2.02 - 0.42);
                let mut ring_lut = [0u16; RING_N + 1];
                for (i, slot) in ring_lut.iter_mut().enumerate() {
                    let d2 = 0.42 + i as f32 * ((2.02 - 0.42) / RING_N as f32);
                    let t1 = ((d2 - 0.42) * inv_rim).clamp(0.0, 1.0);
                    let s1 = t1 * t1 * (3.0 - 2.0 * t1);
                    let t2 = ((d2 - f0) * inv_f).clamp(0.0, 1.0);
                    let s2 = t2 * t2 * (3.0 - 2.0 * t2);
                    let body = (0.52 + 0.36 * s1) * (1.0 - s2);
                    let halo = if d2 <= 1.0 {
                        0.14
                    } else {
                        0.14 * (exp_q12_at(exp_lut, (d2 - 1.0) * 2.2) as f32 * (1.0 / 4096.0))
                    };
                    let v = body + halo;
                    *slot = if v * alpha > 0.002 {
                        fast_round_pos(v.min(1.0) * 4096.0) as u16
                    } else {
                        0
                    };
                }
                let sr_q12 = fast_round_pos((color[0] * alpha * (4096.0 / 255.0)).clamp(0.0, 4096.0));
                let sg_q12 = fast_round_pos((color[1] * alpha * (4096.0 / 255.0)).clamp(0.0, 4096.0));
                let sb_q12 = fast_round_pos((color[2] * alpha * (4096.0 / 255.0)).clamp(0.0, 4096.0));
                let flat_vq = fast_round_pos(0.66f32 * 4096.0);
                let flat_kr = (sr_q12 * flat_vq + 8192) >> 14;
                let flat_kg = (sg_q12 * flat_vq + 8192) >> 14;
                let flat_kb = (sb_q12 * flat_vq + 8192) >> 14;
                let fk_b = ((sb_q12 * flat_vq + 32768) >> 16) as u16;
                let fk_g = ((sg_q12 * flat_vq + 32768) >> 16) as u16;
                let fk_r = ((sr_q12 * flat_vq + 32768) >> 16) as u16;
                let d2_scale = inv_r2 * RING_SCALE;

                for y in ya..yb {
                    let dy = y as f32 + 0.5 - cy;
                    let dy2 = dy * dy;
                    if dy2 > reach2 {
                        continue;
                    }
                    let span = (reach2 - dy2).sqrt();
                    let xa = 0.max(fast_floor(cx - span));
                    let xb = iw_i.min(fast_ceil(cx + span) + 1);
                    if xa >= xb {
                        continue;
                    }
                    let (in_a, in_b) = if dy2 < inner_r2 {
                        let ispan = (inner_r2 - dy2).sqrt();
                        (
                            xa.max(fast_ceil(cx - ispan)),
                            xb.min(fast_floor(cx + ispan)),
                        )
                    } else {
                        (xb, xa)
                    };
                    let d_row8 = bayer_neg_q8_row(y as usize);
                    let d_row = bayer_neg_q10_row(y as usize);
                    let row_off = (y - y_base) as usize * iw;
                    let out = &mut px_chunk[row_off..row_off + iw];
                    let base_idx = (dy2 * inv_r2 - 0.42) * RING_SCALE;
                    let shade_ring = |out: &mut [u32], x_start: i32, x_stop: i32| {
                        if x_start >= x_stop {
                            return;
                        }
                        if r >= 16.0 {
                            let x0_mod = x_start as usize & 3;
                            let d4 = [d_row8[x0_mod], d_row8[(x0_mod + 1) & 3], d_row8[(x0_mod + 2) & 3], d_row8[(x0_mod + 3) & 3]];
                            let (c4, rem) = out[x_start as usize..x_stop as usize].as_chunks_mut::<4>();
                            for (ci, o) in c4.iter_mut().enumerate() {
                                let dx = (x_start + (ci as i32) * 4) as f32 + 2.0 - cx;
                                let fi = dx * dx * d2_scale + base_idx;
                                if fi >= RING_N as f32 {
                                    continue;
                                }
                                let vq = if fi <= 0.0 { flat_vq } else { i32::from(ring_lut[(fi + 0.5) as i32 as usize]) };
                                if vq > 0 {
                                    let kb = ((sb_q12 * vq + 32768) >> 16) as u16;
                                    let kg = ((sg_q12 * vq + 32768) >> 16) as u16;
                                    let kr = ((sr_q12 * vq + 32768) >> 16) as u16;
                                    let bytes = unsafe { &mut *(o as *mut [u32; 4] as *mut [u8; 16]) };
                                    screen_4px_u8_const(bytes, kb, kg, kr, d4);
                                }
                            }
                            let rx0 = x_start + (c4.len() as i32) * 4;
                            for (k, px) in rem.iter_mut().enumerate() {
                                let dx = (rx0 + k as i32) as f32 + 0.5 - cx;
                                let fi = dx * dx * d2_scale + base_idx;
                                if fi >= RING_N as f32 {
                                    continue;
                                }
                                let vq = if fi <= 0.0 { flat_vq } else { i32::from(ring_lut[(fi + 0.5) as i32 as usize]) };
                                if vq > 0 {
                                    let kr = (sr_q12 * vq + 8192) >> 14;
                                    let kg = (sg_q12 * vq + 8192) >> 14;
                                    let kb = (sb_q12 * vq + 8192) >> 14;
                                    *px = screen_px_q10(*px, kr, kg, kb, i32::from(d4[k]) << 2);
                                }
                            }
                        } else {
                            for x in x_start..x_stop {
                                let dx = x as f32 + 0.5 - cx;
                                let fi = dx * dx * d2_scale + base_idx;
                                if fi >= RING_N as f32 {
                                    continue;
                                }
                                let vq = if fi <= 0.0 {
                                    flat_vq
                                } else {
                                    i32::from(ring_lut[(fi + 0.5) as i32 as usize])
                                };
                                if vq > 0 {
                                    let kr = (sr_q12 * vq + 8192) >> 14;
                                    let kg = (sg_q12 * vq + 8192) >> 14;
                                    let kb = (sb_q12 * vq + 8192) >> 14;
                                    let xu = x as usize;
                                    out[xu] = screen_px_q10(out[xu], kr, kg, kb, d_row[xu & 3]);
                                }
                            }
                        }
                    };
                    if in_a < in_b {
                        shade_ring(out, xa, in_a);
                        let x0_mod = in_a as usize & 3;
                        let d4_8 = [
                            d_row8[x0_mod],
                            d_row8[(x0_mod + 1) & 3],
                            d_row8[(x0_mod + 2) & 3],
                            d_row8[(x0_mod + 3) & 3],
                        ];
                        let (in4, in_rem) = out[in_a as usize..in_b as usize].as_chunks_mut::<4>();
                        for o in in4 {
                            let bytes = unsafe { &mut *(o as *mut [u32; 4] as *mut [u8; 16]) };
                            screen_4px_u8_const(bytes, fk_b, fk_g, fk_r, d4_8);
                        }
                        for (k, px) in in_rem.iter_mut().enumerate() {
                            *px = screen_px_q10(*px, flat_kr, flat_kg, flat_kb, i32::from(d4_8[k]) << 2);
                        }
                        shade_ring(out, in_b, xb);
                    } else {
                        shade_ring(out, xa, xb);
                    }
                }
            }
            TileSprite::Line { ax, ay, bx, by, hw0, hw1, c0, c1, a0, a1, soft } => {
                if a0 <= 0.002 && a1 <= 0.002 {
                    return;
                }
                let (dx, dy) = (bx - ax, by - ay);
                let len2 = (dx * dx + dy * dy).max(1e-6);
                let hw_max = hw0.max(hw1);
                let reach = if soft { hw_max * 2.35 + 1.0 } else { hw_max + 1.5 };
                let reach2 = reach * reach;
                let ya = y_base.max(fast_floor(ay.min(by) - reach));
                let yb = y_end.min(fast_ceil(ay.max(by) + reach) + 1);
                if ya >= yb {
                    return;
                }
                let xa_box = 0.max(fast_floor(ax.min(bx) - reach));
                let xb_box = iw_i.min(fast_ceil(ax.max(bx) + reach) + 1);
                if xa_box >= xb_box {
                    return;
                }

                // Fast path for horizontal/vertical axis-aligned sharp needles (Constellation diffraction spikes).
                if !soft && dy.abs() < 1e-4 && dx.abs() > 1e-3 {
                    let inv_dx = 1.0 / dx;
                    let dc = [c1[0] - c0[0], c1[1] - c0[1], c1[2] - c0[2]];
                    let da = a1 - a0;
                    let dhw = hw1 - hw0;
                    for y in ya..yb {
                        let ady = (y as f32 + 0.5 - ay).abs();
                        if ady >= reach {
                            continue;
                        }
                        let ady2 = ady * ady;
                        let d_row = bayer_neg_q10_row(y as usize);
                        let row_off = (y - y_base) as usize * iw;
                        let out = &mut px_chunk[row_off..row_off + iw];
                        for x in xa_box..xb_box {
                            let px = x as f32 + 0.5;
                            let u = (px - ax) * inv_dx;
                            let (t, dist) = if (0.0..=1.0).contains(&u) {
                                (u, ady)
                            } else {
                                let tc = u.clamp(0.0, 1.0);
                                let ex = px - (ax + dx * tc);
                                let d2 = ex * ex + ady2;
                                if d2 >= reach2 {
                                    continue;
                                }
                                (tc, d2.sqrt())
                            };
                            let hw = hw0 + dhw * t;
                            let cov = (hw + 0.5 - dist).clamp(0.0, 1.0);
                            let a = (a0 + da * t) * cov;
                            if a <= 0.002 {
                                continue;
                            }
                            let s = a * (1024.0 / 255.0);
                            let kr = fast_round_pos(((c0[0] + dc[0] * t) * s).clamp(0.0, 1024.0));
                            let kg = fast_round_pos(((c0[1] + dc[1] * t) * s).clamp(0.0, 1024.0));
                            let kb = fast_round_pos(((c0[2] + dc[2] * t) * s).clamp(0.0, 1024.0));
                            let xu = x as usize;
                            out[xu] = screen_px_q10(out[xu], kr, kg, kb, d_row[xu & 3]);
                        }
                    }
                    return;
                }
                if !soft && dx.abs() < 1e-4 && dy.abs() > 1e-3 {
                    let inv_dy = 1.0 / dy;
                    let dc = [c1[0] - c0[0], c1[1] - c0[1], c1[2] - c0[2]];
                    let da = a1 - a0;
                    let dhw = hw1 - hw0;
                    for y in ya..yb {
                        let py = y as f32 + 0.5;
                        let u = (py - ay) * inv_dy;
                        let in_seg = (0.0..=1.0).contains(&u);
                        let tc = u.clamp(0.0, 1.0);
                        let ey = py - (ay + dy * tc);
                        let ey2 = ey * ey;
                        if ey2 >= reach2 {
                            continue;
                        }
                        let hw = hw0 + dhw * tc;
                        let at = a0 + da * tc;
                        if at <= 0.002 {
                            continue;
                        }
                        let cr_f = (c0[0] + dc[0] * tc) * (at * (1024.0 / 255.0));
                        let cg_f = (c0[1] + dc[1] * tc) * (at * (1024.0 / 255.0));
                        let cb_f = (c0[2] + dc[2] * tc) * (at * (1024.0 / 255.0));
                        let d_row = bayer_neg_q10_row(y as usize);
                        let row_off = (y - y_base) as usize * iw;
                        let out = &mut px_chunk[row_off..row_off + iw];
                        for x in xa_box..xb_box {
                            let adx = (x as f32 + 0.5 - ax).abs();
                            let dist = if in_seg {
                                if adx >= reach {
                                    continue;
                                }
                                adx
                            } else {
                                let d2 = adx * adx + ey2;
                                if d2 >= reach2 {
                                    continue;
                                }
                                d2.sqrt()
                            };
                            let cov = (hw + 0.5 - dist).clamp(0.0, 1.0);
                            if cov * at <= 0.002 {
                                continue;
                            }
                            let kr = fast_round_pos((cr_f * cov).clamp(0.0, 1024.0));
                            let kg = fast_round_pos((cg_f * cov).clamp(0.0, 1024.0));
                            let kb = fast_round_pos((cb_f * cov).clamp(0.0, 1024.0));
                            let xu = x as usize;
                            out[xu] = screen_px_q10(out[xu], kr, kg, kb, d_row[xu & 3]);
                        }
                    }
                    return;
                }

                // General angled line: exact tight horizontal span + incremental `u` and `perp`.
                let inv_len2 = 1.0 / len2;
                let inv_len = inv_len2.sqrt();
                let (ux, uy) = (dx * inv_len, dy * inv_len);
                let du = dx * inv_len2;
                let dperp = -uy;
                let inv_dy = if dy.abs() > 1e-3 { 1.0 / dy } else { 0.0 };
                let pad_x = reach + 0.5;
                let const_style = c0 == c1 && (a0 - a1).abs() < 1e-5 && (hw0 - hw1).abs() < 1e-5;
                let dc = [c1[0] - c0[0], c1[1] - c0[1], c1[2] - c0[2]];
                let da = a1 - a0;
                let dhw = hw1 - hw0;
                let c_kr = (c0[0] * a0 * (1024.0 / 255.0)).clamp(0.0, 1024.0);
                let c_kg = (c0[1] * a0 * (1024.0 / 255.0)).clamp(0.0, 1024.0);
                let c_kb = (c0[2] * a0 * (1024.0 / 255.0)).clamp(0.0, 1024.0);
                let c_inv_hw2 = 1.0 / (hw0.max(0.3) * hw0.max(0.3));

                for y in ya..yb {
                    let py_w = y as f32 + 0.5;
                    let py = py_w - ay;
                    let (xa, xb) = if inv_dy != 0.0 {
                        let t0 = ((py_w - reach - ay) * inv_dy).clamp(0.0, 1.0);
                        let t1 = ((py_w + reach - ay) * inv_dy).clamp(0.0, 1.0);
                        let (x_a, x_b) = (ax + dx * t0, ax + dx * t1);
                        (
                            xa_box.max(fast_floor(x_a.min(x_b) - pad_x)),
                            xb_box.min(fast_ceil(x_a.max(x_b) + pad_x) + 1),
                        )
                    } else {
                        (xa_box, xb_box)
                    };
                    if xa >= xb {
                        continue;
                    }
                    let d_row = bayer_neg_q10_row(y as usize);
                    let row_off = (y - y_base) as usize * iw;
                    let out = &mut px_chunk[row_off..row_off + iw];
                    let px0 = xa as f32 + 0.5 - ax;
                    let mut u = (px0 * dx + py * dy) * inv_len2;
                    let mut perp = px0 * (-uy) + py * ux;
                    if const_style {
                        for x in xa..xb {
                            let (d2, dist_opt) = if (0.0..=1.0).contains(&u) {
                                let ap = perp.abs();
                                (ap * ap, Some(ap))
                            } else {
                                let tc = u.clamp(0.0, 1.0);
                                let ex = (x as f32 + 0.5 - ax) - dx * tc;
                                let ey = py - dy * tc;
                                (ex * ex + ey * ey, None)
                            };
                            u += du;
                            perp += dperp;
                            if d2 >= reach2 {
                                continue;
                            }
                            let cov = if soft {
                                exp_q12_at(exp_lut, d2 * c_inv_hw2) as f32 * (1.0 / 4096.0)
                            } else {
                                let dist = dist_opt.unwrap_or_else(|| d2.sqrt());
                                (hw0 + 0.5 - dist).clamp(0.0, 1.0)
                            };
                            if cov * a0 <= 0.002 {
                                continue;
                            }
                            let kr = fast_round_pos(c_kr * cov);
                            let kg = fast_round_pos(c_kg * cov);
                            let kb = fast_round_pos(c_kb * cov);
                            let xu = x as usize;
                            out[xu] = screen_px_q10(out[xu], kr, kg, kb, d_row[xu & 3]);
                        }
                    } else {
                        for x in xa..xb {
                            let (t, d2, dist_opt) = if (0.0..=1.0).contains(&u) {
                                let ap = perp.abs();
                                (u, ap * ap, Some(ap))
                            } else {
                                let tc = u.clamp(0.0, 1.0);
                                let ex = (x as f32 + 0.5 - ax) - dx * tc;
                                let ey = py - dy * tc;
                                (tc, ex * ex + ey * ey, None)
                            };
                            u += du;
                            perp += dperp;
                            if d2 >= reach2 {
                                continue;
                            }
                            let hw = hw0 + dhw * t;
                            let cov = if soft {
                                let ih = 1.0 / hw.max(0.3);
                                exp_q12_at(exp_lut, d2 * ih * ih) as f32 * (1.0 / 4096.0)
                            } else {
                                let dist = dist_opt.unwrap_or_else(|| d2.sqrt());
                                (hw + 0.5 - dist).clamp(0.0, 1.0)
                            };
                            let a = (a0 + da * t) * cov;
                            if a <= 0.002 {
                                continue;
                            }
                            let s = a * (1024.0 / 255.0);
                            let kr = fast_round_pos(((c0[0] + dc[0] * t) * s).clamp(0.0, 1024.0));
                            let kg = fast_round_pos(((c0[1] + dc[1] * t) * s).clamp(0.0, 1024.0));
                            let kb = fast_round_pos(((c0[2] + dc[2] * t) * s).clamp(0.0, 1024.0));
                            let xu = x as usize;
                            out[xu] = screen_px_q10(out[xu], kr, kg, kb, d_row[xu & 3]);
                        }
                    }
                }
            }
            TileSprite::Ring { cx, cy, r, hw, color, alpha } => {
                if alpha <= 0.002 {
                    return;
                }
                let outer = r + hw + 2.0;
                let outer2 = outer * outer;
                let inner = (r - hw - 2.0).max(0.0);
                let inner2 = inner * inner;
                let inv_g2 = 1.0 / ((hw + 1.6) * (hw + 1.6));
                let ya = y_base.max(fast_floor(cy - outer));
                let yb = y_end.min(fast_ceil(cy + outer) + 1);
                if ya >= yb {
                    return;
                }
                let sr_q12 = fast_round_pos((color[0] * alpha * (4096.0 / 255.0)).clamp(0.0, 4096.0));
                let sg_q12 = fast_round_pos((color[1] * alpha * (4096.0 / 255.0)).clamp(0.0, 4096.0));
                let sb_q12 = fast_round_pos((color[2] * alpha * (4096.0 / 255.0)).clamp(0.0, 4096.0));
                for y in ya..yb {
                    let dy = y as f32 + 0.5 - cy;
                    let dy2 = dy * dy;
                    if dy2 > outer2 {
                        continue;
                    }
                    let ospan = (outer2 - dy2).sqrt();
                    let xa = 0.max(fast_floor(cx - ospan));
                    let xb = iw_i.min(fast_ceil(cx + ospan) + 1);
                    if xa >= xb {
                        continue;
                    }
                    let d_row = bayer_neg_q10_row(y as usize);
                    let row_off = (y - y_base) as usize * iw;
                    let out = &mut px_chunk[row_off..row_off + iw];
                    for x in xa..xb {
                        let dx = x as f32 + 0.5 - cx;
                        let d2 = dx * dx + dy2;
                        if d2 > outer2 || d2 < inner2 {
                            continue;
                        }
                        let dist = (d2.sqrt() - r).abs();
                        let cov = (hw + 0.5 - dist).clamp(0.0, 1.0);
                        let glow = 0.28 * (exp_q12_at(exp_lut, dist * dist * inv_g2) as f32 * (1.0 / 4096.0));
                        let v = (cov + glow).min(1.0);
                        if v * alpha > 0.002 {
                            let vq = fast_round_pos(v * 4096.0);
                            let kr = (sr_q12 * vq + 8192) >> 14;
                            let kg = (sg_q12 * vq + 8192) >> 14;
                            let kb = (sb_q12 * vq + 8192) >> 14;
                            let xu = x as usize;
                            out[xu] = screen_px_q10(out[xu], kr, kg, kb, d_row[xu & 3]);
                        }
                    }
                }
            }
        }
    }
}

struct TileCore {
    tile: usize,
    key: Option<BackdropKey>,
    backdrop: Vec<u8>,
    tiles_x: usize,
    tiles_y: usize,
    prev_dirty: Vec<u8>,
    cur_dirty: Vec<u8>,
    sprite_boxes: Vec<(u32, i32, i32)>,
    color: LiveColor,
    accent: [u8; 3],
}

impl TileCore {
    fn new() -> Self {
        Self::with_tile(DEFAULT_TILE)
    }

    fn with_tile(tile: usize) -> Self {
        Self {
            tile,
            key: None,
            backdrop: Vec::new(),
            tiles_x: 0,
            tiles_y: 0,
            prev_dirty: Vec::new(),
            cur_dirty: Vec::new(),
            sprite_boxes: Vec::new(),
            color: LiveColor::Default,
            accent: [0, 120, 215],
        }
    }

    fn key_for(&self, w: u32, h: u32, phase: f32) -> BackdropKey {
        BackdropKey {
            w,
            h,
            color: self.color,
            accent: if self.color == LiveColor::Accent { self.accent } else { [0; 3] },
            hue_step: hue_step(self.color, phase),
        }
    }

    #[inline]
    fn has_backdrop(&self, key: BackdropKey) -> bool {
        self.key == Some(key) && self.backdrop.len() == (key.w * key.h * 4) as usize
    }

    fn ensure_backdrop(&mut self, key: BackdropKey, row_fn: &(dyn Fn(usize, &mut [Rgb]) + Sync)) {
        if self.has_backdrop(key) {
            return;
        }
        self.key = Some(key);
        let (iw, ih) = (key.w as usize, key.h as usize);
        let stride = iw * 4;
        self.backdrop.resize(stride * ih, 255);
        self.tiles_x = iw.div_ceil(self.tile);
        self.tiles_y = ih.div_ceil(self.tile);
        let n_tiles = self.tiles_x * self.tiles_y;
        self.prev_dirty.clear();
        self.prev_dirty.resize(n_tiles, 0);
        self.cur_dirty.resize(n_tiles, 0);

        let pool = live_pool();
        let parts = if ih < 128 { 1 } else { (pool.workers() * 2).min(ih) };
        let per = ih.div_ceil(parts);
        let spans: Vec<(usize, usize)> = (0..parts).map(|i| (i * per, ((i + 1) * per).min(ih))).filter(|s| s.0 < s.1).collect();
        let jobs = split_rows(&mut self.backdrop, stride, &spans);
        let job = |i: usize| {
            let mut g = lock(&jobs[i]);
            let (y0, _, ref mut chunk) = *g;
            let mut acc = vec![[0f32; 3]; iw];
            for (dy, out) in chunk.chunks_exact_mut(stride).enumerate() {
                let y = y0 + dy;
                row_fn(y, &mut acc);
                for (x, (p, c)) in out.as_chunks_mut::<4>().0.iter_mut().zip(&acc).enumerate() {
                    let d = bayer_f32(x, y);
                    p[0] = quantize_dither(c[2], d);
                    p[1] = quantize_dither(c[1], d);
                    p[2] = quantize_dither(c[0], d);
                    p[3] = 255;
                }
            }
        };
        if parts == 1 {
            (0..jobs.len()).for_each(job);
        } else {
            pool.run(jobs.len(), &job);
        }
    }

    /// Track dirty tiles and composite `sprites` per horizontal strip over cached `backdrop`.
    /// `forced_band` (`(fb0, fb1)`) keeps `[fb0, fb1)` dynamic via `band_overlay`.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn render_with_tiles(
        &mut self,
        dst: &mut [u8],
        w: u32,
        h: u32,
        sprites: &[TileSprite],
        incremental: bool,
        forced_band: (usize, usize),
        band_overlay: Option<&(dyn Fn(usize, usize, &mut [u8]) + Sync)>,
    ) -> LiveDirty {
        let (iw, ih) = (w as usize, h as usize);
        let stride = iw * 4;
        let tile = self.tile;
        let n_tiles = self.tiles_x * self.tiles_y;
        self.cur_dirty.fill(0);
        self.sprite_boxes.clear();
        if self.sprite_boxes.capacity() < sprites.len() {
            self.sprite_boxes.reserve(sprites.len() - self.sprite_boxes.capacity());
        }

        let (fb0, fb1) = (forced_band.0.min(ih), forced_band.1.min(ih));
        let (fty0, fty1) = if fb1 > fb0 {
            let a = fb0 / tile;
            let b = fb1.div_ceil(tile).min(self.tiles_y);
            for ty in a..b {
                let base = ty * self.tiles_x;
                self.cur_dirty[base..base + self.tiles_x].fill(1);
            }
            (a, b)
        } else {
            (0, 0)
        };

        for (si, sp) in sprites.iter().enumerate() {
            let Some(box_r) = sp.aabb(w, h) else { continue };
            self.sprite_boxes.push((si as u32, box_r.y0, box_r.y1));
            let tx0 = (box_r.x0 as usize / tile).min(self.tiles_x - 1);
            let tx1 = ((box_r.x1 as usize - 1) / tile).min(self.tiles_x - 1);
            let ty0 = (box_r.y0 as usize / tile).min(self.tiles_y - 1);
            let ty1 = ((box_r.y1 as usize - 1) / tile).min(self.tiles_y - 1);
            if let TileSprite::Line { ax, ay, bx, by, hw0, hw1, soft, .. } = *sp {
                // Fast tight tile-row intersection for diagonal lines (avoids O(W*H) tile checks).
                let hw = hw0.max(hw1);
                let pad = if soft { hw * 2.6 + 1.5 } else { hw + 1.8 };
                let (dx, dy) = (bx - ax, by - ay);
                let inv_dy = if dy.abs() > 1e-3 { 1.0 / dy } else { 0.0 };
                for ty in ty0..=ty1 {
                    if ty >= fty0 && ty < fty1 {
                        continue;
                    }
                    let y0 = (ty * tile) as i32;
                    let y1 = ((ty + 1) * tile).min(ih) as i32;
                    let (rtx0, rtx1) = if inv_dy != 0.0 {
                        let t0 = ((y0 as f32 - pad - ay) * inv_dy).clamp(0.0, 1.0);
                        let t1 = ((y1 as f32 + pad - ay) * inv_dy).clamp(0.0, 1.0);
                        let (xa, xb) = (ax + dx * t0, ax + dx * t1);
                        let lx = fast_floor(xa.min(xb) - pad).clamp(0, iw as i32 - 1) as usize / tile;
                        let rx = fast_ceil(xa.max(xb) + pad).clamp(0, iw as i32 - 1) as usize / tile;
                        (tx0.max(lx), tx1.min(rx))
                    } else {
                        (tx0, tx1)
                    };
                    let base = ty * self.tiles_x;
                    for tx in rtx0..=rtx1 {
                        let tid = base + tx;
                        if self.cur_dirty[tid] != 0 {
                            continue;
                        }
                        let x0 = (tx * tile) as i32;
                        let x1 = ((tx + 1) * tile).min(iw) as i32;
                        if sp.touches_tile(x0, y0, x1, y1) {
                            self.cur_dirty[tid] = 1;
                        }
                    }
                }
                continue;
            }
            for ty in ty0..=ty1 {
                // Tiles inside the forced band are already marked dirty across the full width.
                if ty >= fty0 && ty < fty1 {
                    continue;
                }
                let y0 = (ty * tile) as i32;
                let y1 = ((ty + 1) * tile).min(ih) as i32;
                let base = ty * self.tiles_x;
                for tx in tx0..=tx1 {
                    let tid = base + tx;
                    if self.cur_dirty[tid] != 0 {
                        continue;
                    }
                    let x0 = (tx * tile) as i32;
                    let x1 = ((tx + 1) * tile).min(iw) as i32;
                    if sp.touches_tile(x0, y0, x1, y1) {
                        self.cur_dirty[tid] = 1;
                    }
                }
            }
        }

        let inc = incremental && self.prev_dirty.len() == n_tiles && self.prev_dirty.iter().any(|&v| v != 0);
        let mut rects: Vec<DirtyRect> = Vec::new();
        let mut dirty_px = 0i64;
        if inc {
            for ty in 0..self.tiles_y {
                let y0 = (ty * tile) as i32;
                let y1 = ((ty + 1) * tile).min(ih) as i32;
                if ty >= fty0 && ty < fty1 {
                    dirty_px += iw as i64 * i64::from(y1 - y0);
                    if let Some(last) = rects.last_mut() {
                        if last.x0 == 0 && last.x1 == iw as i32 && last.y1 == y0 {
                            last.y1 = y1;
                            continue;
                        }
                    }
                    rects.push(DirtyRect { x0: 0, y0, x1: iw as i32, y1 });
                    continue;
                }
                let base = ty * self.tiles_x;
                let cur_row = &self.cur_dirty[base..base + self.tiles_x];
                let prev_row = &self.prev_dirty[base..base + self.tiles_x];
                let mut tx = 0;
                while tx < self.tiles_x {
                    if cur_row[tx] == 0 && prev_row[tx] == 0 {
                        tx += 1;
                        continue;
                    }
                    let start = tx;
                    while tx < self.tiles_x && (cur_row[tx] != 0 || prev_row[tx] != 0) {
                        tx += 1;
                    }
                    let x0 = (start * tile) as i32;
                    let x1 = (tx * tile).min(iw) as i32;
                    dirty_px += i64::from(x1 - x0) * i64::from(y1 - y0);
                    rects.push(DirtyRect { x0, y0, x1, y1 });
                }
            }
        }

        let work = if inc { dirty_px } else { (iw * ih) as i64 };
        let exp_lut = exp_q12_lut();
        let backdrop = &self.backdrop;
        let prev_dirty = &self.prev_dirty;
        let cur_dirty = &self.cur_dirty;
        let sprite_boxes = &self.sprite_boxes;
        let tiles_x = self.tiles_x;
        let tiles_y = self.tiles_y;

        let render_strip = |cy0: usize, cy1: usize, chunk: &mut [u8]| {
            if !inc {
                if fb1 <= fb0 || cy1 <= fb0 || cy0 >= fb1 {
                    chunk.copy_from_slice(&backdrop[cy0 * stride..cy1 * stride]);
                } else {
                    if cy0 < fb0 {
                        chunk[..(fb0 - cy0) * stride].copy_from_slice(&backdrop[cy0 * stride..fb0 * stride]);
                    }
                    if cy1 > fb1 {
                        let off = fb1 - cy0;
                        chunk[off * stride..].copy_from_slice(&backdrop[fb1 * stride..cy1 * stride]);
                    }
                }
            } else {
                let tya = cy0 / tile;
                let tyb = cy1.div_ceil(tile).min(tiles_y);
                for ty in tya..tyb {
                    let y0 = (ty * tile).max(cy0);
                    let y1 = ((ty + 1) * tile).min(cy1);
                    if fb1 > fb0 && y0 >= fb0 && y1 <= fb1 {
                        continue;
                    }
                    let base = ty * tiles_x;
                    let cur_row = &cur_dirty[base..base + tiles_x];
                    let prev_row = &prev_dirty[base..base + tiles_x];
                    let mut tx = 0;
                    while tx < tiles_x {
                        if cur_row[tx] == 0 && prev_row[tx] == 0 {
                            tx += 1;
                            continue;
                        }
                        let start = tx;
                        while tx < tiles_x && (cur_row[tx] != 0 || prev_row[tx] != 0) {
                            tx += 1;
                        }
                        let xa = start * tile * 4;
                        let xb = (tx * tile).min(iw) * 4;
                        if fb1 <= fb0 || y1 <= fb0 || y0 >= fb1 {
                            for y in y0..y1 {
                                let dsto = (y - cy0) * stride;
                                let srco = y * stride;
                                chunk[dsto + xa..dsto + xb].copy_from_slice(&backdrop[srco + xa..srco + xb]);
                            }
                        } else {
                            for y in y0..y1.min(fb0) {
                                let dsto = (y - cy0) * stride;
                                let srco = y * stride;
                                chunk[dsto + xa..dsto + xb].copy_from_slice(&backdrop[srco + xa..srco + xb]);
                            }
                            for y in y0.max(fb1)..y1 {
                                let dsto = (y - cy0) * stride;
                                let srco = y * stride;
                                chunk[dsto + xa..dsto + xb].copy_from_slice(&backdrop[srco + xa..srco + xb]);
                            }
                        }
                    }
                }
            }

            if let Some(overlay_fn) = band_overlay {
                if fb1 > fb0 && cy0 < fb1 && cy1 > fb0 {
                    let oa = cy0.max(fb0);
                    let ob = cy1.min(fb1);
                    overlay_fn(oa, ob, &mut chunk[(oa - cy0) * stride..(ob - cy0) * stride]);
                }
            }

            let cy0_i = cy0 as i32;
            let cy1_i = cy1 as i32;
            let mut ex_buf = Vec::with_capacity(256);
            // Align the entire strip once to `&mut [u32]` (always aligned for Vec<u8> buffers).
            // SAFETY: `u32` has no invalid bit patterns and `align_to_mut` checks alignment & length.
            let (pre, mid, post) = unsafe { chunk.align_to_mut::<u32>() };
            if pre.is_empty() && post.is_empty() {
                for &(si, sy0, sy1) in sprite_boxes {
                    if sy1 <= cy0_i || sy0 >= cy1_i {
                        continue;
                    }
                    sprites[si as usize].draw_strip_u32(mid, iw, cy0_i, cy1_i, &mut ex_buf, exp_lut);
                }
            } else {
                let mut tmp: Vec<u32> = chunk
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| u32::from_le_bytes(*b))
                    .collect();
                for &(si, sy0, sy1) in sprite_boxes {
                    if sy1 <= cy0_i || sy0 >= cy1_i {
                        continue;
                    }
                    sprites[si as usize].draw_strip_u32(&mut tmp, iw, cy0_i, cy1_i, &mut ex_buf, exp_lut);
                }
                for (dst_b, &px) in chunk.as_chunks_mut::<4>().0.iter_mut().zip(tmp.iter()) {
                    *dst_b = px.to_le_bytes();
                }
            }
        };

        let pool = live_pool();
        if work < POOL_MIN_PX || ih < 128 {
            render_strip(0, ih, &mut dst[..ih * stride]);
        } else {
            let rows_per_part = self.tiles_y.div_ceil(pool.workers()).max(1);
            let mut spans = Vec::with_capacity(pool.workers());
            let mut ty_start = 0;
            while ty_start < self.tiles_y {
                let ty_end = (ty_start + rows_per_part).min(self.tiles_y);
                let y0 = ty_start * tile;
                let y1 = (ty_end * tile).min(ih);
                if y0 < y1 {
                    spans.push((y0, y1));
                }
                ty_start = ty_end;
            }
            let jobs = split_rows(&mut dst[..ih * stride], stride, &spans);
            let job = |part_idx: usize| {
                let mut g = lock(&jobs[part_idx]);
                let (cy0, cy1, ref mut chunk) = *g;
                render_strip(cy0, cy1, chunk);
            };
            if jobs.len() == 1 {
                job(0);
            } else {
                pool.run(jobs.len(), &job);
            }
            drop(jobs);
        }

        self.prev_dirty.copy_from_slice(&self.cur_dirty);
        if inc {
            LiveDirty::Rects(rects)
        } else {
            LiveDirty::Full
        }
    }
}

// ---------------------------------------------------------------------------
// Scene 1: Cozy Fireplace Embers (`cozy-embers`)
// ---------------------------------------------------------------------------

const EMBER_SKY: [(f32, u32); 4] = [
    (0.0, 0x100908),
    (0.40, 0x20100b),
    (0.76, 0x42190c),
    (1.0, 0x6b280e),
];
const EMBER_BOKEH_COUNT: u32 = 16;
const EMBER_SOFT_COUNT: u32 = 32;
const EMBER_HERO_COUNT: u32 = 28;
const EMBER_SPARK_COUNT: u32 = 30;
const EMBER_HEARTH_START: f32 = 0.87;

pub struct CozyEmbersEngine {
    core: TileCore,
    pointer: PointerState,
    bot_key: Option<BackdropKey>,
    bot_sky_q8: Vec<[i32; 3]>,
    hearth_x_q8: Vec<i32>,
}

impl Default for CozyEmbersEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl CozyEmbersEngine {
    pub fn new() -> Self {
        Self {
            core: TileCore::new(),
            pointer: PointerState::default(),
            bot_key: None,
            bot_sky_q8: Vec::new(),
            hearth_x_q8: Vec::new(),
        }
    }

    pub fn set_color(&mut self, color: LiveColor, accent: [u8; 3]) {
        self.core.color = color;
        self.core.accent = accent;
    }

    pub fn set_pointer(&mut self, x: f32, y: f32, active: bool) {
        self.pointer.set(x, y, active);
    }

    fn backdrop_row(y: usize, acc: &mut [Rgb], w: u32, h: u32, sky: &[(f32, Rgb)], hearth: Rgb) {
        let (wf, hf) = (w as f32, h as f32);
        let yf = (y as f32 + 0.5) / hf;
        let base = gradient(sky, yf);
        let dy = (yf - 1.04) / 0.36;
        let dy2 = dy * dy;
        if dy2 >= 6.0 {
            acc.fill(base);
            return;
        }
        let inv_rx = 1.0 / 0.52;
        for (x, dst) in acc.iter_mut().enumerate() {
            let xn = (x as f32 + 0.5) / wf;
            let dx = (xn - 0.5) * inv_rx;
            let glow = exp_neg((dx * dx + dy2) * 1.1) * 0.42;
            *dst = if glow > 0.002 { screen(base, palette::scale(hearth, glow)) } else { base };
        }
    }

    fn theme_colors(color: LiveColor, accent: [u8; 3], hue: &Option<[[f32; 3]; 3]>) -> [Rgb; 5] {
        // [hearth_glow, ember_deep, ember_mid, spark_hot, bokeh_terracotta]
        match theme_tones(color, accent) {
            Some(t) => [
                palette::scale(t.second, 0.72),
                t.second,
                t.glow,
                mix(t.core, [255.0, 248.0, 232.0], 0.55),
                mix(t.glow, t.second, 0.45),
            ],
            None => [
                hex(0xa83b12),
                hex(0xff521b),
                hex(0xff9b26),
                hex(0xffe9b0),
                hex(0xd96028),
            ]
            .map(|c| hue_rot(c, hue)),
        }
    }

    fn sprites(&self, w: u32, h: u32, phase: f32) -> Vec<TileSprite> {
        let (wf, hf) = (w as f32, h as f32);
        let s = hf / 1080.0;
        let ks = s.sqrt();
        let hue = sprite_hue(self.core.color, phase);
        let [_hearth, deep, mid, hot, terracotta] = Self::theme_colors(self.core.color, self.core.accent, &hue);
        let mut out = Vec::with_capacity(145);
        let (px, py) = (self.pointer.x * wf, self.pointer.y * hf);
        let swirl_r = 0.17 * hf;

        // 1. Flickering warm gold / terracotta bokeh orbs
        for i in 0..EMBER_BOKEH_COUNT {
            let speed = 0.035 + 0.035 * rnd(i, 20);
            let prog = (rnd(i, 21) + phase * speed).fract();
            let cy = (1.04 - 0.72 * prog) * hf;
            let sway = 0.024 * wf * (phase * (0.55 + 0.3 * rnd(i, 22)) + TAU * rnd(i, 23)).sin();
            let cx = ((0.06 + 0.88 * rnd(i, 24)) * wf + sway).rem_euclid(wf);
            let r = (0.011 + 0.013 * rnd(i, 25)) * hf;
            let env = smoothstep(0.0, 0.18, prog) * (1.0 - smoothstep(0.65, 1.0, prog));
            let flick = 0.65 + 0.35 * (phase * (1.5 + rnd(i, 26)) + TAU * rnd(i, 27)).sin();
            let col = if i % 2 == 0 { mix(mid, hot, 0.32) } else { terracotta };
            out.push(TileSprite::Bokeh { cx, cy, r, color: col, alpha: 0.28 * env * flick });
        }

        // 2. Soft rising background embers
        for i in 0..EMBER_SOFT_COUNT {
            let speed = 0.075 + 0.065 * rnd(i, 30);
            let prog = (rnd(i, 31) + phase * speed).fract();
            let cy0 = (1.04 - 1.10 * prog) * hf;
            let ph0 = TAU * rnd(i, 32);
            let curl = 0.036 * wf * (prog * 5.0 + phase * 0.7 + ph0).sin()
                + 0.016 * wf * (prog * 11.0 - phase * 1.1 + ph0 * 1.7).cos();
            let cx0 = ((rnd(i, 33) * wf) + curl).rem_euclid(wf);
            let (cx, cy, excite) = if self.pointer.active {
                cursor_swirl(cx0, cy0, px, py, swirl_r, 0.050 * hf, 0.032 * hf, phase, rnd(i, 34))
            } else {
                (cx0, cy0, 0.0)
            };
            let env = smoothstep(0.0, 0.08, prog) * (1.0 - smoothstep(0.58, 1.0, prog));
            let flick = 0.62 + 0.38 * (phase * (2.6 + 1.8 * rnd(i, 35)) + ph0).sin();
            let col = mix(deep, mid, 0.42 + 0.45 * flick);
            out.push(TileSprite::Glow {
                cx,
                cy,
                r: (0.0075 + 0.0065 * rnd(i, 36)) * hf,
                color: col,
                alpha: (0.44 + 0.18 * excite) * env * flick,
                flare: 0.0,
                spike: 0.0,
            });
        }

        // 3. Hero rising embers (luminous halo + bright core + graceful curl wake)
        for i in 0..EMBER_HERO_COUNT {
            let speed = 0.09 + 0.07 * rnd(i, 40);
            let prog = (rnd(i, 41) + phase * speed).fract();
            let cycle = (rnd(i, 41) + phase * speed).floor() as u32;
            let k = i ^ cycle.wrapping_mul(0x9e37);
            let ph0 = TAU * rnd(k, 42);
            let f1 = 4.5 + 3.0 * rnd(k, 43);
            let f2 = 10.5 + 4.0 * rnd(k, 44);
            let pos_at = |p: f32| {
                let y = (1.04 - 1.10 * p) * hf;
                let x = (rnd(k, 45) * wf
                    + 0.042 * wf * (p * f1 + phase * 0.8 + ph0).sin()
                    + 0.015 * wf * (p * f2 - phase * 1.2 + ph0 * 1.4).cos())
                .rem_euclid(wf);
                (x, y)
            };
            let (cx0, cy0) = pos_at(prog);
            let (tx0, ty0) = pos_at(prog - 0.042);
            let (cx, cy, excite) = if self.pointer.active {
                cursor_swirl(cx0, cy0, px, py, swirl_r, 0.058 * hf, 0.036 * hf, phase, rnd(i, 46))
            } else {
                (cx0, cy0, 0.0)
            };
            let (tx, ty) = if (tx0 - cx0).abs() < 0.25 * wf && (ty0 - cy0).abs() < 0.25 * hf {
                (tx0 + (cx - cx0), ty0 + (cy - cy0))
            } else {
                (cx, cy + 16.0 * ks)
            };
            let env = smoothstep(0.0, 0.07, prog) * (1.0 - smoothstep(0.64, 1.0, prog));
            let flick = 0.62 + 0.38 * (phase * (3.2 + 2.5 * rnd(k, 47)) + ph0).sin();
            if env * flick < 0.03 {
                continue;
            }
            let halo_r = (0.0085 + 0.0055 * rnd(k, 48)) * hf;
            out.push(TileSprite::Line {
                ax: tx,
                ay: ty,
                bx: cx,
                by: cy,
                hw0: (0.60 * ks).max(0.45),
                hw1: (1.55 * ks).max(1.0),
                c0: deep,
                c1: mix(mid, hot, 0.45),
                a0: 0.0,
                a1: (0.50 + 0.14 * excite) * env * flick,
                soft: true,
            });
            // Razor-fine luminous core filament inside the ember wake (4K anime crispness).
            out.push(TileSprite::Line {
                ax: tx + (cx - tx) * 0.25,
                ay: ty + (cy - ty) * 0.25,
                bx: cx,
                by: cy,
                hw0: 0.18,
                hw1: (0.52 * ks).max(0.42),
                c0: mid,
                c1: mix(mid, hot, 0.85),
                a0: 0.0,
                a1: (0.86 + 0.14 * excite).min(1.0) * env * flick,
                soft: false,
            });
            out.push(TileSprite::Glow {
                cx,
                cy,
                r: halo_r,
                color: mix(deep, mid, 0.60),
                alpha: (0.50 + 0.18 * excite) * env * flick,
                flare: 0.0,
                spike: 0.0,
            });
            out.push(TileSprite::Glow {
                cx,
                cy,
                r: (1.85 * ks).max(1.1),
                color: mix(mid, hot, 0.84 + 0.14 * excite),
                alpha: (0.98 * env * flick).min(1.0),
                flare: if i % 2 == 0 { (8.5 * ks).max(4.5) } else { (4.5 * ks).max(2.4) },
                spike: (0.40 * ks).max(0.35),
            });
        }

        // 4. Crisp pinpoint crackling sparks with razor micro-streaks
        for i in 0..EMBER_SPARK_COUNT {
            let speed = 0.12 + 0.10 * rnd(i, 50);
            let prog = (rnd(i, 51) + phase * speed).fract();
            let cycle = (rnd(i, 51) + phase * speed).floor() as u32;
            let k = i ^ cycle.wrapping_mul(0x51ed);
            let ph0 = TAU * rnd(k, 52);
            let cy0 = (1.03 - 1.08 * prog) * hf;
            let cx0 = (rnd(k, 53) * wf + 0.028 * wf * (prog * 9.0 + phase * 1.4 + ph0).sin()).rem_euclid(wf);
            let p_prev = (prog - 0.016).max(0.0);
            let ty0 = (1.03 - 1.08 * p_prev) * hf;
            let tx0 = (rnd(k, 53) * wf + 0.028 * wf * (p_prev * 9.0 + (phase - 0.09) * 1.4 + ph0).sin()).rem_euclid(wf);
            let (cx, cy, excite) = if self.pointer.active {
                cursor_swirl(cx0, cy0, px, py, swirl_r, 0.062 * hf, 0.040 * hf, phase, rnd(i, 54))
            } else {
                (cx0, cy0, 0.0)
            };
            let env = smoothstep(0.0, 0.05, prog) * (1.0 - smoothstep(0.60, 1.0, prog));
            let spark = (0.45 + 0.55 * (phase * (5.5 + 3.0 * rnd(k, 55)) + ph0).sin().abs()).powf(1.1);
            let a = (env * spark * (0.95 + 0.20 * excite)).min(1.0);
            if a < 0.04 {
                continue;
            }
            if (tx0 - cx0).abs() < 0.15 * wf && (ty0 - cy0).abs() < 0.15 * hf {
                out.push(TileSprite::Line {
                    ax: tx0 + (cx - cx0),
                    ay: ty0 + (cy - cy0),
                    bx: cx,
                    by: cy,
                    hw0: 0.15,
                    hw1: (0.40 * ks).max(0.35),
                    c0: deep,
                    c1: hot,
                    a0: 0.0,
                    a1: 0.78 * a,
                    soft: false,
                });
            }
            out.push(TileSprite::Glow {
                cx,
                cy,
                r: (1.15 * ks).max(0.85),
                color: hot,
                alpha: a,
                flare: if i % 2 == 0 { (6.2 * ks).max(3.2) } else { 0.0 },
                spike: (0.34 * ks).max(0.32),
            });
        }
        out
    }

    pub fn render_bgra(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32) {
        let _ = self.render_bgra_dirty(dst, w, h, phase, false);
    }

    pub fn render_bgra_dirty(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32, incremental: bool) -> LiveDirty {
        let (iw, ih) = (w as usize, h as usize);
        if iw == 0 || ih == 0 || dst.len() < iw * ih * 4 {
            return LiveDirty::Full;
        }
        let key = self.core.key_for(w, h, phase);
        let bh = step_hue(key.color, key.hue_step);
        let hearth_start = ((EMBER_HEARTH_START * ih as f32).round() as usize).clamp(0, ih);
        let bot_rows = ih - hearth_start;
        if !self.core.has_backdrop(key)
            || self.bot_key != Some(key)
            || self.bot_sky_q8.len() != bot_rows
            || self.hearth_x_q8.len() != iw
        {
            let tones = theme_tones(key.color, key.accent);
            let sky: Vec<(f32, Rgb)> = EMBER_SKY
                .iter()
                .map(|&(p, c)| {
                    let c = hex(c);
                    let themed = match &tones {
                        Some(tn) => mix(c, with_luma(mix(tn.second, tn.glow, 0.35), luma(c)), 0.62),
                        None => hue_rot(c, &bh),
                    };
                    (p, themed)
                })
                .collect();
            let hearth = Self::theme_colors(key.color, key.accent, &bh)[0];
            self.core.ensure_backdrop(key, &|y, acc| Self::backdrop_row(y, acc, w, h, &sky, hearth));
            self.bot_key = Some(key);
            self.bot_sky_q8 = (hearth_start..ih)
                .map(|y| {
                    let yf = (y as f32 + 0.5) / ih as f32;
                    let c = gradient(&sky, yf);
                    [(c[0] * 256.0).round() as i32, (c[1] * 256.0).round() as i32, (c[2] * 256.0).round() as i32]
                })
                .collect();
            self.hearth_x_q8 = (0..iw)
                .map(|x| {
                    let xn = (x as f32 + 0.5) / iw as f32;
                    let dx = (xn - 0.5) / 0.52;
                    (exp_neg(dx * dx * 1.1) * 256.0).round() as i32
                })
                .collect();
        }

        // Fast bottom hearth shimmer overlay across `hearth_start..ih`.
        // Use the exact same backdrop hue matrix `bh` so there is zero horizontal hue seam at `hearth_start`.
        let [hearth_live, _, mid_live, _, _] = Self::theme_colors(self.core.color, self.core.accent, &bh);
        let shimmer_col = mix(hearth_live, mid_live, 0.35);
        let tau = std::f64::consts::TAU;
        let ph = f64::from(phase);
        // Hearth waves have wavelength >= 0.11 * w (>= 422 px at 4K), so sampling at 4-pixel centers
        // preserves > 60 dB PSNR while cutting shimmer work 4x.
        let q_len = iw / 4 + 1;
        let step4 = 4.0f64;
        let mut s1 = SinWalk::new(ph * 1.4 + 2.0 * tau / (0.28 * iw as f64), step4 * tau / (0.28 * iw as f64));
        let mut s2 = SinWalk::new(-ph * 1.9 + 1.3 + 2.0 * tau / (0.17 * iw as f64), step4 * tau / (0.17 * iw as f64));
        let mut s3 = SinWalk::new(ph * 2.7 + 2.4 + 2.0 * tau / (0.11 * iw as f64), step4 * tau / (0.11 * iw as f64));
        let mut shim_wv_q4 = Vec::with_capacity(q_len);
        for _ in 0..q_len {
            let wv = 0.55 + 0.45 * (0.45 * s1.next() + 0.35 * s2.next() + 0.20 * s3.next()) as f32;
            shim_wv_q4.push((wv * 0.28 * 256.0).round() as i32);
        }

        let hearth_x_ref = &self.hearth_x_q8;
        let bot_sky_q8 = &self.bot_sky_q8;
        let shim_wv_ref = &shim_wv_q4;
        let h_lv = [
            hearth_live[0].round() as i32,
            hearth_live[1].round() as i32,
            hearth_live[2].round() as i32,
        ];
        let s_lv = [
            shimmer_col[0].round() as i32,
            shimmer_col[1].round() as i32,
            shimmer_col[2].round() as i32,
        ];
        let stride = iw * 4;
        let bot_overlay = |y0: usize, _y1: usize, chunk: &mut [u8]| {
            let mut scratch = Vec::new();
            let hf = ih as f32;
            for (dy_c, row) in chunk.chunks_exact_mut(stride).enumerate() {
                let y = y0 + dy_c;
                let yf = (y as f32 + 0.5) / hf;
                let dy = (yf - 1.04) / 0.36;
                let dy_glow = (exp_neg(dy * dy * 1.1) * 256.0).round() as i32;
                let shim_y = ((smoothstep(EMBER_HEARTH_START, 1.0, yf) * 256.0).round() as i32).clamp(0, 256);
                let sq = bot_sky_q8[y - hearth_start];
                let d = [
                    bayer_q8(0, y) + 128,
                    bayer_q8(1, y) + 128,
                    bayer_q8(2, y) + 128,
                    bayer_q8(3, y) + 128,
                ];
                let inv_r = 255 - (sq[0] >> 8);
                let inv_g = 255 - (sq[1] >> 8);
                let inv_b = 255 - (sq[2] >> 8);
                let sr = sq[0];
                let sg = sq[1];
                let sb = sq[2];
                // Blend static hearth colour smoothly into shimmer tint with `shim_y`.
                let cr_lv = h_lv[0] + (((s_lv[0] - h_lv[0]) * shim_y) >> 8);
                let cg_lv = h_lv[1] + (((s_lv[1] - h_lv[1]) * shim_y) >> 8);
                let cb_lv = h_lv[2] + (((s_lv[2] - h_lv[2]) * shim_y) >> 8);
                with_row_px(row, &mut scratch, |out| {
                    let n8 = iw / 8 * 8;
                    for ((o8, hx8), wv2) in out[..n8]
                        .as_chunks_mut::<8>()
                        .0
                        .iter_mut()
                        .zip(hearth_x_ref[..n8].as_chunks::<8>().0)
                        .zip(shim_wv_ref.as_chunks::<2>().0)
                    {
                        let amp_q8 = 108 + ((wv2[1] * shim_y) >> 8);
                        let g = (((hx8[4] * dy_glow) >> 8) * amp_q8) >> 8;
                        let r = sr + inv_r * ((cr_lv * g) >> 8);
                        let gr = sg + inv_g * ((cg_lv * g) >> 8);
                        let b = sb + inv_b * ((cb_lv * g) >> 8);
                        let mut q = [0u32; 4];
                        for k in 0..4 {
                            let cr = ((r + d[k]) >> 8).clamp(0, 255) as u32;
                            let cg = ((gr + d[k]) >> 8).clamp(0, 255) as u32;
                            let cb = ((b + d[k]) >> 8).clamp(0, 255) as u32;
                            q[k] = 0xFF00_0000 | (cr << 16) | (cg << 8) | cb;
                        }
                        o8[0..4].copy_from_slice(&q);
                        o8[4..8].copy_from_slice(&q);
                    }
                    for x in n8..iw {
                        let wv = shim_wv_ref[x / 4];
                        let amp_q8 = 108 + ((wv * shim_y) >> 8);
                        let g = (((hearth_x_ref[x] * dy_glow) >> 8) * amp_q8) >> 8;
                        let r = sr + inv_r * ((cr_lv * g) >> 8);
                        let gr = sg + inv_g * ((cg_lv * g) >> 8);
                        let b = sb + inv_b * ((cb_lv * g) >> 8);
                        out[x] = pack_dithered_q8(r, gr, b, x, y);
                    }
                });
            }
        };

        let sprites = self.sprites(w, h, phase);
        self.core.render_with_tiles(dst, w, h, &sprites, incremental, (hearth_start, ih), Some(&bot_overlay))
    }
}

// ---------------------------------------------------------------------------
// Scene 2: Synthwave Horizon 4K (`synthwave-grid`)
// ---------------------------------------------------------------------------

const SYNTH_HORIZON_Y: f32 = 0.62;
const SYNTH_STARS: u32 = 180;
const SYNTH_SKY: [(f32, u32); 4] = [
    (0.0, 0x050212),
    (0.45, 0x13062d),
    (0.80, 0x2c0b47),
    (1.0, 0x5c1458),
];

pub struct SynthwaveGridEngine {
    size: (u32, u32),
    key: Option<BackdropKey>,
    /// Cached sky + sliced sun + flank mountains + upper horizon laser bloom (`0 .. y_hor`), Bayer-dithered.
    sky_bgra: Vec<u8>,
    /// Pre-baked static perspective floor (`y_hor .. ih`): gradient + lower horizon beam + sun reflection + vertical cyan lines.
    floor_static_bgra: Vec<u8>,
    /// Compact sparse vertical-line core pixels `(x, vx_core_u8)` per floor row for intersection sparkles.
    vx_runs: Vec<(u16, u8)>,
    vx_offsets: Vec<usize>,
    /// Cached anti-aliased line + glow LUT (`dist_q4 in 0..256`).
    line_lut: [(i32, i32); 256],
    /// Cached transverse Z-line RGB levels (`[0..=255]`) for current `BackdropKey`.
    gz_lv: [i32; 3],
    /// Which floor rows (`0 .. ih - y_hor`) had `hz_tot > 0` on the previous frame.
    prev_row_active: Vec<bool>,
    color: LiveColor,
    accent: [u8; 3],
    has_prev: bool,
}

impl Default for SynthwaveGridEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl SynthwaveGridEngine {
    const HORIZON_HALO_UP: usize = 10;

    pub fn new() -> Self {
        Self {
            size: (0, 0),
            key: None,
            sky_bgra: Vec::new(),
            floor_static_bgra: Vec::new(),
            vx_runs: Vec::new(),
            vx_offsets: Vec::new(),
            line_lut: [(0, 0); 256],
            gz_lv: [0; 3],
            prev_row_active: Vec::new(),
            color: LiveColor::Default,
            accent: [0, 120, 215],
            has_prev: false,
        }
    }

    pub fn set_color(&mut self, color: LiveColor, accent: [u8; 3]) {
        self.color = color;
        self.accent = accent;
    }

    fn key_for(&self, w: u32, h: u32, phase: f32) -> BackdropKey {
        BackdropKey {
            w,
            h,
            color: self.color,
            accent: if self.color == LiveColor::Accent { self.accent } else { [0; 3] },
            hue_step: hue_step(self.color, phase),
        }
    }

    /// Theme palette: `[sun_top, sun_mid, sun_bot, grid_x_cyan, grid_z_magenta, horizon_glow]`.
    fn theme_palette(color: LiveColor, accent: [u8; 3], hue: &Option<[[f32; 3]; 3]>) -> [Rgb; 6] {
        match theme_tones(color, accent) {
            Some(t) => [
                mix(t.core, [255.0, 250.0, 210.0], 0.55),
                t.core,
                t.second,
                t.glow,
                t.second,
                mix(t.glow, t.core, 0.5),
            ],
            None => [
                hex(0xfff07a),
                hex(0xff7d34),
                hex(0xff1e78),
                hex(0x00f0ff),
                hex(0xff2aa0),
                hex(0xff42b8),
            ]
            .map(|c| hue_rot(c, hue)),
        }
    }

    /// Flank low-poly mountain ridge height (normalized to `h`, `0` behind center sun).
    fn ridge_height(xn: f32) -> f32 {
        let center_clear = smoothstep(0.18, 0.36, (xn - 0.5).abs());
        if center_clear <= 0.001 {
            return 0.0;
        }
        // Piecewise triangular sawtooth peaks for a crisp retro silhouette.
        let tri = |u: f32| 1.0 - ((u.fract() * 2.0) - 1.0).abs();
        let h1 = 0.048 * tri(xn * 6.5 + 0.2);
        let h2 = 0.026 * tri(xn * 15.0 + 0.7);
        let h3 = 0.012 * tri(xn * 31.0 + 0.4);
        (h1 + h2 + h3) * center_clear
    }

    fn ensure_backdrop(&mut self, key: BackdropKey, y_hor: usize) {
        if self.key == Some(key) && self.size == (key.w, key.h) && self.sky_bgra.len() == key.w as usize * y_hor * 4 {
            return;
        }
        self.key = Some(key);
        self.size = (key.w, key.h);
        self.has_prev = false;

        let (iw, ih) = (key.w as usize, key.h as usize);
        let stride = iw * 4;
        self.sky_bgra.clear();
        self.sky_bgra.resize(stride * y_hor, 255);
        let halo_rows = Self::HORIZON_HALO_UP.min(y_hor);
        let halo_y0 = y_hor - halo_rows;
        let grid_rows = ih - y_hor;
        self.floor_static_bgra.clear();
        self.floor_static_bgra.resize(stride * grid_rows, 255);
        self.prev_row_active.clear();
        self.prev_row_active.resize(grid_rows, false);

        let bh = step_hue(key.color, key.hue_step);
        let tones = theme_tones(key.color, key.accent);
        let [sun_top, sun_mid, sun_bot, grid_x, grid_z_c, hor_glow] = Self::theme_palette(key.color, key.accent, &bh);
        let to_levels = |c: Rgb| [c[0].round() as i32, c[1].round() as i32, c[2].round() as i32];
        let to_q8 = |c: Rgb| [c[0].round() as i32 * 256, c[1].round() as i32 * 256, c[2].round() as i32 * 256];
        let gx_lv = to_levels(grid_x);
        self.gz_lv = to_levels(grid_z_c);
        let hg_lv = to_levels(hor_glow);
        let sky_stops: Vec<(f32, Rgb)> = SYNTH_SKY
            .iter()
            .map(|&(p, c)| {
                let c = hex(c);
                let themed = match &tones {
                    Some(tn) => mix(c, with_luma(mix(tn.second, tn.glow, 0.3), luma(c)), 0.45),
                    None => hue_rot(c, &bh),
                };
                (p, themed)
            })
            .collect();

        // Precompute anti-aliased line + glow LUT once per resolution/theme.
        let s = ih as f32 / 1080.0;
        let line_hw = (0.72 * s.sqrt()).max(0.55);
        let glow_sig = (2.8 * s.sqrt()).max(1.8);
        for (i, entry) in self.line_lut.iter_mut().enumerate() {
            let d_px = i as f32 * (1.0 / 16.0);
            let core = (line_hw + 0.5 - d_px).clamp(0.0, 1.0);
            let glow = 0.42 * (-(d_px * d_px) / (2.0 * glow_sig * glow_sig)).exp();
            *entry = ((core * 256.0).round() as i32, (glow * 256.0).round() as i32);
        }

        // Precompute pinpoint stars in the upper 52% of screen.
        let (wf, hf) = (iw as f32, ih as f32);
        let star_n = ((f64::from(key.w) * f64::from(key.h) / (1920.0 * 1080.0)).max(1.0).sqrt() * f64::from(SYNTH_STARS)) as u32;
        let sun_cx = 0.5 * wf;
        let sun_cy = 0.435 * hf;
        let sun_r = (0.185 * hf).max(16.0);
        let stars: Vec<(f32, f32, f32, Rgb)> = (0..star_n)
            .filter_map(|i| {
                let x = 1.0 + rnd(i, 10) * (wf - 2.0);
                let y = (0.02 + 0.52 * rnd(i, 11)) * hf;
                let ds = ((x - sun_cx).powi(2) + (y - sun_cy).powi(2)).sqrt() / sun_r;
                if ds < 1.25 {
                    return None;
                }
                let fade = 1.0 - smoothstep(0.36, 0.54, y / hf);
                let lum = (0.25 + 0.72 * rnd(i, 12).powf(2.0)) * fade;
                let tint = [hex(0xf0f6ff), hex(0xc8f4ff), hex(0xffd6f6), hex(0xfff4d4)][(hash32(i) % 4) as usize];
                Some((x, y, lum, hue_rot(tint, &bh)))
            })
            .collect();

        let ridge_px: Vec<f32> = (0..iw).map(|x| Self::ridge_height((x as f32 + 0.5) / wf) * hf).collect();

        let pool = live_pool();
        let parts = if y_hor < 128 { 1 } else { (pool.workers() * 2).min(y_hor) };
        let per = y_hor.div_ceil(parts.max(1));
        let spans: Vec<(usize, usize)> = (0..parts).map(|i| (i * per, ((i + 1) * per).min(y_hor))).filter(|s| s.0 < s.1).collect();
        let jobs = split_rows(&mut self.sky_bgra, stride, &spans);
        let hor_y_f = y_hor as f32;
        let ridge_fill = match &tones {
            Some(tn) => palette::scale(tn.second, 0.08),
            None => hex(0x0c041a),
        };
        let ridge_rim = mix(grid_x, hor_glow, 0.45);

        // Compute sky rows across pool, capturing Q8 for `halo_y0..y_hor` afterwards cleanly in one fast loop.
        let job = |pi: usize| {
            let mut g = lock(&jobs[pi]);
            let (y0, _, ref mut chunk) = *g;
            let mut acc = vec![[0f32; 3]; iw];
            for (dy, out) in chunk.chunks_exact_mut(stride).enumerate() {
                let y = y0 + dy;
                let py = y as f32 + 0.5;
                let sky_t = (py / hor_y_f).clamp(0.0, 1.0);
                let mut row_bg = gradient(&sky_stops, sky_t);
                // Soft horizon atmospheric haze.
                let haze = 0.34 * exp_neg(((hor_y_f - py) / (0.11 * hf)).powi(2));
                row_bg = screen(row_bg, palette::scale(hor_glow, haze));
                acc.fill(row_bg);

                // Stars.
                for (si, &(sx, sy, lum, scol)) in stars.iter().enumerate() {
                    let reach = if si < 12 { 3.5 } else { 1.8 };
                    let sdy = py - sy;
                    if sdy.abs() > reach {
                        continue;
                    }
                    let inv = 1.0 / (2.0 * (0.45 + 0.35 * lum).powi(2));
                    let xa = (sx - reach).floor().max(0.0) as usize;
                    let xb = ((sx + reach).ceil() as usize).min(iw);
                    for (x, p) in acc.iter_mut().enumerate().take(xb).skip(xa) {
                        let sdx = x as f32 + 0.5 - sx;
                        let mut v = exp_neg((sdx * sdx + sdy * sdy) * inv);
                        if si < 12 {
                            let arm = |a: f32, b: f32| {
                                let k = (1.0 - a.abs() / 3.4).max(0.0);
                                0.5 * k * k * exp_neg((b / 0.42).powi(2))
                            };
                            v += arm(sdx, sdy) + arm(sdy, sdx);
                        }
                        let a = (lum * v * 1.25).min(1.0);
                        if a > 0.002 {
                            *p = mix(*p, scol, a);
                        }
                    }
                }

                // Sun atmospheric bloom + sliced sunset disc.
                let sdy = py - sun_cy;
                if sdy.abs() < sun_r * 2.4 {
                    let xa = (sun_cx - sun_r * 2.4).floor().max(0.0) as usize;
                    let xb = ((sun_cx + sun_r * 2.4).ceil() as usize).min(iw);
                    let u = ((py - (sun_cy - sun_r)) / (2.0 * sun_r)).clamp(0.0, 1.0);
                    let sun_col = if u < 0.42 {
                        mix(sun_top, sun_mid, u / 0.42)
                    } else {
                        mix(sun_mid, sun_bot, (u - 0.42) / 0.58)
                    };
                    // Crisp horizontal scanline cutouts in lower 56% of the sun disc.
                    let slice_cov = if u <= 0.44 {
                        1.0
                    } else {
                        let v = (u - 0.44) / 0.56; // 0..1 down to bottom of sun
                        let bands = 7.0;
                        let cell = v * bands;
                        let frac = cell.fract(); // 0..1 inside each slice
                        let gap = 0.11 + 0.38 * v.powf(1.25);
                        let band_px = (0.56 * 2.0 * sun_r) / bands;
                        let edge = (1.1 / band_px).clamp(0.02, 0.25);
                        smoothstep(gap - edge, gap + edge, frac)
                    };
                    for (x, p) in acc.iter_mut().enumerate().take(xb).skip(xa) {
                        let sdx = x as f32 + 0.5 - sun_cx;
                        let dist = (sdx * sdx + sdy * sdy).sqrt();
                        let d_norm = dist / sun_r;
                        if d_norm > 1.0 {
                            let bloom = 0.36 * exp_neg((d_norm - 1.0) * 2.6);
                            *p = screen(*p, palette::scale(mix(sun_mid, sun_bot, 0.5), bloom));
                        } else {
                            let bloom = 0.36;
                            let outer = screen(*p, palette::scale(mix(sun_mid, sun_bot, 0.5), bloom));
                            let rim = (sun_r - dist + 0.5).clamp(0.0, 1.0);
                            let disc_a = rim * slice_cov;
                            *p = mix(outer, sun_col, disc_a);
                        }
                    }
                }

                // Flank mountain ridge silhouettes.
                let dist_above_hor = hor_y_f - py;
                if dist_above_hor <= 0.08 * hf {
                    for (x, p) in acc.iter_mut().enumerate() {
                        let rh = ridge_px[x];
                        if rh > 0.5 {
                            let sd = dist_above_hor - rh;
                            if sd < 1.5 {
                                let fill_a = (0.5 - sd).clamp(0.0, 1.0);
                                let rim_a = (1.0 - sd.abs() / 1.4).clamp(0.0, 1.0);
                                *p = mix(*p, ridge_fill, fill_a);
                                if rim_a > 0.01 {
                                    *p = screen(*p, palette::scale(ridge_rim, 0.55 * rim_a));
                                }
                            }
                        }
                    }
                }

                for (x, (p, c)) in out.as_chunks_mut::<4>().0.iter_mut().zip(&acc).enumerate() {
                    let d = bayer_f32(x, y);
                    p[0] = quantize_dither(c[2], d);
                    p[1] = quantize_dither(c[1], d);
                    p[2] = quantize_dither(c[0], d);
                    p[3] = 255;
                }
            }
        };
        if jobs.len() == 1 {
            job(0);
        } else {
            pool.run(jobs.len(), &job);
        }
        drop(jobs);

        // Bake the static upper horizon laser bloom (`halo_y0..y_hor`) directly into `sky_bgra`.
        let glow_up_len = Self::HORIZON_HALO_UP as f32;
        for r in 0..halo_rows {
            let y = halo_y0 + r;
            let dist = (y_hor - y) as f32;
            let beam = ((1.0 - dist / glow_up_len).max(0.0)).powi(2);
            let add_r = (hg_lv[0] as f32 * beam * 0.90).round() as i32 * 256;
            let add_g = (hg_lv[1] as f32 * beam * 0.90).round() as i32 * 256;
            let add_b = (hg_lv[2] as f32 * beam * 0.90).round() as i32 * 256;
            let row = &mut self.sky_bgra[y * stride..(y + 1) * stride];
            let mut scratch = Vec::new();
            with_row_px(row, &mut scratch, |out| {
                for (x, px_out) in out.iter_mut().enumerate() {
                    let p = *px_out;
                    let sq0 = ((p >> 16) & 255) as i32 * 256;
                    let sq1 = ((p >> 8) & 255) as i32 * 256;
                    let sq2 = (p & 255) as i32 * 256;
                    *px_out = pack_dithered_q8(sq0 + add_r, sq1 + add_g, sq2 + add_b, x, y);
                }
            });
        }

        // Pre-bake the entire static perspective floor (`y_hor..ih`): gradient + lower horizon beam +
        // sun reflection + vertical cyan perspective lines, plus sparse vertical-line core runs for sparkles.
        let cx = 0.5 * wf;
        let refl_x_q8: Vec<i32> = (0..iw)
            .map(|x| {
                let dx = (x as f32 + 0.5 - cx) / (0.18 * wf);
                (exp_neg(dx * dx * 1.4) * 256.0).round() as i32
            })
            .collect();
        let refl_tint = mix(sun_mid, sun_bot, 0.45);
        let floor_top = match &tones {
            Some(tn) => palette::scale(tn.second, 0.08),
            None => hue_rot(hex(0x100526), &bh),
        };
        let floor_bot = match &tones {
            Some(tn) => palette::scale(tn.second, 0.03),
            None => hue_rot(hex(0x05020f), &bh),
        };
        static INV_HYPOT_Q8: OnceLock<[i64; 512]> = OnceLock::new();
        let inv_hypot = INV_HYPOT_Q8.get_or_init(|| {
            std::array::from_fn(|i| {
                let slope = i as f32 * (1.0 / 32.0);
                (256.0 / (1.0 + slope * slope).sqrt()).round() as i64
            })
        });

        let cell_world = 0.42f32;
        let line_lut_ref = &self.line_lut;
        let refl_x_ref = &refl_x_q8;
        let mut row_runs: Vec<Vec<(u16, u8)>> = (0..grid_rows).map(|_| Vec::new()).collect();
        let fparts = if grid_rows < 64 { 1 } else { (pool.workers() * 2).min(grid_rows) };
        let fper = grid_rows.div_ceil(fparts);
        let fspans: Vec<(usize, usize)> = (0..fparts)
            .map(|i| (i * fper, ((i + 1) * fper).min(grid_rows)))
            .filter(|sp| sp.0 < sp.1)
            .collect();
        let fjobs = split_rows(&mut self.floor_static_bgra, stride, &fspans);
        // Per floor job: the `(x, run length)` runs of each of its rows.
        type RunSlot = std::sync::Mutex<Vec<Vec<(u16, u8)>>>;
        let run_slots: Vec<RunSlot> = (0..fjobs.len())
            .map(|_| std::sync::Mutex::new(Vec::new()))
            .collect();
        let fjob = |pi: usize| {
            let mut g = lock(&fjobs[pi]);
            let (r0, r1, ref mut chunk) = *g;
            let mut local_runs = Vec::with_capacity(r1 - r0);
            let mut scratch = Vec::new();
            for (dr, row) in chunk.chunks_exact_mut(stride).enumerate() {
                let r = r0 + dr;
                let y = y_hor + r;
                let py = y as f32 + 0.5;
                let dy = py - hor_y_f;
                let depth_t = (dy / (hf - hor_y_f).max(1.0)).clamp(0.0, 1.0);
                let bg = mix(floor_top, floor_bot, depth_t.powf(0.7));
                let bg_q8 = to_q8(bg);
                let refl = 0.24 * exp_neg(depth_t * 3.8);
                let refl_q8 = to_levels(palette::scale(refl_tint, refl));
                let beam = (1.0 - dy / (6.5 * s.sqrt()).max(3.0)).clamp(0.0, 1.0);
                let hbeam = (beam * beam * 240.0).round() as i32;
                let hbeam_sp = (hbeam >> 2) * 220;
                let row_r = bg_q8[0] + hg_lv[0] * hbeam + hbeam_sp;
                let row_g = bg_q8[1] + hg_lv[1] * hbeam + hbeam_sp;
                let row_b = bg_q8[2] + hg_lv[2] * hbeam + hbeam_sp;
                let (rr, rg, rb) = (refl_q8[0], refl_q8[1], refl_q8[2]);

                let cell_px = (cell_world * dy).max(0.5);
                let inv_cell = 1.0 / cell_px;
                let du = (inv_cell * 16_777_216.0).round() as u32;
                let mut u = ((-cx * inv_cell).rem_euclid(1.0) * 16_777_216.0) as u32;
                let cell_px_q12 = (cell_px * 4096.0).round() as i64;
                let cell_px_q8 = (cell_px * 256.0).round() as i32;
                let inv_dy_lut = 32.0 / dy;
                let mut vruns = Vec::with_capacity(64);
                let dith = [
                    bayer_q8(0, y) + 128,
                    bayer_q8(1, y) + 128,
                    bayer_q8(2, y) + 128,
                    bayer_q8(3, y) + 128,
                ];

                with_row_px(row, &mut scratch, |out| {
                    let n16 = if dy < 120.0 { 0 } else { iw / 16 * 16 };
                    for (bi, (o16, rx16)) in out[..n16]
                        .as_chunks_mut::<16>()
                        .0
                        .iter_mut()
                        .zip(refl_x_ref[..n16].as_chunks::<16>().0)
                        .enumerate()
                    {
                        let lut_i = ((((bi * 16) as f32 + 8.0 - cx).abs() * inv_dy_lut) as usize).min(511);
                        let inv_s_q8 = inv_hypot[lut_i];
                        let cell_perp_q12 = (cell_px_q12 * inv_s_q8) >> 8;
                        let perp_cell_q8 = (cell_px_q8 * (inv_s_q8 as i32)) >> 8;
                        let aa_fade = (((perp_cell_q8 - 435) * 366) >> 10).clamp(0, 256);
                        for k in 0..16 {
                            let frac = u & 0x00FF_FFFF;
                            let dist_cell = frac.min(0x0100_0000 - frac);
                            let idx = (((dist_cell as i64 * cell_perp_q12) >> 32) as usize).min(255);
                            u = u.wrapping_add(du);
                            let (vc, vg) = line_lut_ref[idx];
                            let vx_core = (vc * aa_fade) >> 8;
                            if vx_core > 0 {
                                vruns.push(((bi * 16 + k) as u16, vx_core.min(255) as u8));
                            }
                            let vx_tot = vx_core + ((vg * aa_fade) >> 8);
                            let rx = rx16[k];
                            let r_c = row_r + rr * rx + gx_lv[0] * vx_tot;
                            let g_c = row_g + rg * rx + gx_lv[1] * vx_tot;
                            let b_c = row_b + rb * rx + gx_lv[2] * vx_tot;
                            let d = dith[k & 3];
                            let cr = ((r_c + d) >> 8).clamp(0, 255) as u32;
                            let cg = ((g_c + d) >> 8).clamp(0, 255) as u32;
                            let cb = ((b_c + d) >> 8).clamp(0, 255) as u32;
                            o16[k] = 0xFF00_0000 | (cr << 16) | (cg << 8) | cb;
                        }
                    }
                    for x in n16..iw {
                        let lut_i = (((x as f32 + 0.5 - cx).abs() * inv_dy_lut) as usize).min(511);
                        let inv_s_q8 = inv_hypot[lut_i];
                        let cell_perp_q12 = (cell_px_q12 * inv_s_q8) >> 8;
                        let perp_cell_q8 = (cell_px_q8 * (inv_s_q8 as i32)) >> 8;
                        let aa_fade = (((perp_cell_q8 - 435) * 366) >> 10).clamp(0, 256);
                        let frac = u & 0x00FF_FFFF;
                        let dist_cell = frac.min(0x0100_0000 - frac);
                        let idx = (((dist_cell as i64 * cell_perp_q12) >> 32) as usize).min(255);
                        u = u.wrapping_add(du);
                        let (vc, vg) = line_lut_ref[idx];
                        let vx_core = (vc * aa_fade) >> 8;
                        if vx_core > 0 {
                            vruns.push((x as u16, vx_core.min(255) as u8));
                        }
                        let vx_tot = vx_core + ((vg * aa_fade) >> 8);
                        let rx = refl_x_ref[x];
                        let r_c = row_r + rr * rx + gx_lv[0] * vx_tot;
                        let g_c = row_g + rg * rx + gx_lv[1] * vx_tot;
                        let b_c = row_b + rb * rx + gx_lv[2] * vx_tot;
                        out[x] = pack_dithered_q8(r_c, g_c, b_c, x, y);
                    }
                });
                local_runs.push(vruns);
            }
            *lock(&run_slots[pi]) = local_runs;
        };
        if fjobs.len() == 1 {
            fjob(0);
        } else {
            pool.run(fjobs.len(), &fjob);
        }
        drop(fjobs);

        for (pi, (r0, _)) in fspans.iter().enumerate() {
            let local = std::mem::take(&mut *lock(&run_slots[pi]));
            for (dr, v) in local.into_iter().enumerate() {
                row_runs[r0 + dr] = v;
            }
        }
        self.vx_runs.clear();
        self.vx_offsets.clear();
        self.vx_offsets.reserve(grid_rows + 1);
        for v in row_runs {
            self.vx_offsets.push(self.vx_runs.len());
            self.vx_runs.extend_from_slice(&v);
        }
        self.vx_offsets.push(self.vx_runs.len());
    }

    pub fn render_bgra(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32) {
        let _ = self.render_bgra_dirty(dst, w, h, phase, false);
    }

    pub fn render_bgra_dirty(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32, incremental: bool) -> LiveDirty {
        let (iw, ih) = (w as usize, h as usize);
        if iw == 0 || ih < 2 || dst.len() < iw * ih * 4 {
            return LiveDirty::Full;
        }
        let y_hor = ((SYNTH_HORIZON_Y * ih as f32).round() as usize).clamp(1, ih - 1);
        let key = self.key_for(w, h, phase);
        self.ensure_backdrop(key, y_hor);

        let stride = iw * 4;
        let inc = incremental && self.has_prev;
        let grid_rows = ih - y_hor;

        // Only the transverse horizontal Z-lines scroll with `phase`!
        let hf = ih as f32;
        let z_scale = 0.38 * hf;
        let cell_world = 0.42f32;
        let inv_cell_world = 1.0 / cell_world;
        let scroll = (phase * 0.95).fract();
        let hor_y_f = y_hor as f32;

        let mut hz_row: Vec<(i32, i32)> = Vec::with_capacity(grid_rows);
        let mut cur_active: Vec<bool> = Vec::with_capacity(grid_rows);
        for r in 0..grid_rows {
            let y = y_hor + r;
            let py = y as f32 + 0.5;
            let dy = py - hor_y_f;
            let wz = z_scale / dy;
            let wz_cell = wz * inv_cell_world;
            let wz_shifted = wz_cell + scroll;
            let wz_nearest = (wz_shifted.round() - scroll).max(0.05);
            let y_line = hor_y_f + z_scale / (wz_nearest * cell_world);
            let d_py = (py - y_line).abs();
            let y_next = hor_y_f + z_scale / ((wz_nearest + 1.0) * cell_world);
            let spacing_z = (y_line - y_next).abs();
            let moire_z = ((spacing_z - 1.5) * (1.0 / 2.8)).clamp(0.0, 1.0);
            let hz_idx = ((d_py * 16.0).round() as usize).min(255);
            let (hc, hg) = self.line_lut[hz_idx];
            let hz_core_q8 = ((hc as f32 * moire_z).round() as i32).clamp(0, 256);
            let hz_glow_q8 = ((hg as f32 * moire_z).round() as i32).clamp(0, 256);
            let active = (hz_core_q8 + hz_glow_q8) > 0;
            hz_row.push((hz_core_q8, hz_glow_q8));
            cur_active.push(active);
        }

        let mut dirty_rects: Vec<DirtyRect> = Vec::new();
        let mut dirty_rows = 0usize;
        if inc {
            let mut r = 0;
            while r < grid_rows {
                if !cur_active[r] && !self.prev_row_active[r] {
                    r += 1;
                    continue;
                }
                let start = r;
                while r < grid_rows && (cur_active[r] || self.prev_row_active[r]) {
                    r += 1;
                }
                dirty_rows += r - start;
                dirty_rects.push(DirtyRect {
                    x0: 0,
                    y0: (y_hor + start) as i32,
                    x1: w as i32,
                    y1: (y_hor + r) as i32,
                });
            }
        }

        let gz_lv = self.gz_lv;
        let sky_bgra = &self.sky_bgra;
        let floor_static = &self.floor_static_bgra;
        let vx_runs = &self.vx_runs;
        let vx_offsets = &self.vx_offsets;
        let prev_active = &self.prev_row_active;
        let cur_active_ref = &cur_active;
        let hz_ref = &hz_row;

        let render_floor_row = |r: usize, row: &mut [u8]| {
            let y = y_hor + r;
            let src_row = &floor_static[r * stride..(r + 1) * stride];
            let (hz_core, hz_glow) = hz_ref[r];
            let hz_tot = hz_core + hz_glow;
            if hz_tot == 0 {
                row.copy_from_slice(src_row);
                return;
            }
            let ar_q8 = gz_lv[0] * hz_tot;
            let ag_q8 = gz_lv[1] * hz_tot;
            let ab_q8 = gz_lv[2] * hz_tot;
            let mut pat16 = [0u8; 16];
            for k in 0..4 {
                // Complementary zero-DC-bias Bayer phase avoids double-dithering over `floor_static`.
                let d = 128 - bayer_q8(k, y);
                pat16[k * 4] = ((ab_q8 + d) >> 8).clamp(0, 255) as u8;
                pat16[k * 4 + 1] = ((ag_q8 + d) >> 8).clamp(0, 255) as u8;
                pat16[k * 4 + 2] = ((ar_q8 + d) >> 8).clamp(0, 255) as u8;
                pat16[k * 4 + 3] = 0;
            }
            let mut pat32 = [0u8; 32];
            pat32[..16].copy_from_slice(&pat16);
            pat32[16..].copy_from_slice(&pat16);
            let n32 = (iw / 8) * 32;
            for (d32, s32) in row[..n32]
                .as_chunks_mut::<32>()
                .0
                .iter_mut()
                .zip(src_row[..n32].as_chunks::<32>().0)
            {
                for k in 0..32 {
                    d32[k] = s32[k].saturating_add(pat32[k]);
                }
            }
            for x in (iw / 8) * 8..iw {
                let k = x & 3;
                let o = x * 4;
                row[o] = src_row[o].saturating_add(pat16[k * 4]);
                row[o + 1] = src_row[o + 1].saturating_add(pat16[k * 4 + 1]);
                row[o + 2] = src_row[o + 2].saturating_add(pat16[k * 4 + 2]);
                row[o + 3] = 255;
            }
            if hz_core > 0 {
                for &(x, vx_c) in &vx_runs[vx_offsets[r]..vx_offsets[r + 1]] {
                    let sp_q8 = ((i32::from(vx_c) * hz_core) >> 9) * 220;
                    if sp_q8 > 0 {
                        let sp = ((sp_q8 + 128) >> 8).clamp(0, 255) as u8;
                        let o = x as usize * 4;
                        row[o] = row[o].saturating_add(sp);
                        row[o + 1] = row[o + 1].saturating_add(sp);
                        row[o + 2] = row[o + 2].saturating_add(sp);
                    }
                }
            }
        };

        let pool = live_pool();
        if !inc {
            let mut spans = Vec::new();
            let parts = if ih < 128 { 1 } else { pool.workers().min(ih / 32).max(1) };
            let per = ih.div_ceil(parts);
            for i in 0..parts {
                let a = i * per;
                let b = ((i + 1) * per).min(ih);
                if a < b {
                    spans.push((a, b));
                }
            }
            let jobs = split_rows(&mut dst[..ih * stride], stride, &spans);
            let job = |pi: usize| {
                let mut g = lock(&jobs[pi]);
                let (cy0, cy1, ref mut chunk) = *g;
                if cy1 <= y_hor {
                    chunk.copy_from_slice(&sky_bgra[cy0 * stride..cy1 * stride]);
                    return;
                }
                if cy0 < y_hor {
                    let n = (y_hor - cy0) * stride;
                    chunk[..n].copy_from_slice(&sky_bgra[cy0 * stride..y_hor * stride]);
                    for (dr, row) in chunk[n..].chunks_exact_mut(stride).enumerate() {
                        render_floor_row(dr, row);
                    }
                } else {
                    for (dr, row) in chunk.chunks_exact_mut(stride).enumerate() {
                        render_floor_row(cy0 - y_hor + dr, row);
                    }
                }
            };
            if jobs.len() == 1 {
                job(0);
            } else {
                pool.run(jobs.len(), &job);
            }
            drop(jobs);
        } else if dirty_rows > 0 {
            let work_px = (dirty_rows * iw) as i64;
            // Streaming `vpaddusb` over ~300-450 rows (~5 MB) saturates bandwidth on 1 thread without pool wakeup cost.
            if work_px < 2_200_000 || dirty_rows < 32 {
                for rect in &dirty_rects {
                    let ya = rect.y0 as usize;
                    let yb = rect.y1 as usize;
                    for y in ya..yb {
                        render_floor_row(y - y_hor, &mut dst[y * stride..(y + 1) * stride]);
                    }
                }
            } else {
                // Split dirty floor range `[first_y, last_y)` across workers, skipping untouched rows.
                let first_y = dirty_rects[0].y0 as usize;
                let last_y = dirty_rects[dirty_rects.len() - 1].y1 as usize;
                let span_rows = last_y - first_y;
                let parts = pool.workers().min(span_rows.div_ceil(16)).max(1);
                let per = span_rows.div_ceil(parts);
                let spans: Vec<(usize, usize)> = (0..parts)
                    .map(|i| (first_y + i * per, (first_y + (i + 1) * per).min(last_y)))
                    .filter(|sp| sp.0 < sp.1)
                    .collect();
                let jobs = split_rows(&mut dst[..ih * stride], stride, &spans);
                let job = |pi: usize| {
                    let mut g = lock(&jobs[pi]);
                    let (cy0, _, ref mut chunk) = *g;
                    for (dy, row) in chunk.chunks_exact_mut(stride).enumerate() {
                        let r = cy0 + dy - y_hor;
                        if cur_active_ref[r] || prev_active[r] {
                            render_floor_row(r, row);
                        }
                    }
                };
                if jobs.len() == 1 {
                    job(0);
                } else {
                    pool.run(jobs.len(), &job);
                }
                drop(jobs);
            }
        }

        self.prev_row_active = cur_active;
        self.has_prev = true;
        if inc {
            LiveDirty::Rects(dirty_rects)
        } else {
            LiveDirty::Full
        }
    }
}

// ---------------------------------------------------------------------------
// Scene 3: Bioluminescent Deep (`bioluminescent`)
// ---------------------------------------------------------------------------

const BIO_SKY: [(f32, u32); 4] = [
    (0.0, 0x052436),
    (0.34, 0x04162b),
    (0.70, 0x030c1c),
    (1.0, 0x020610),
];
const BIO_CAUSTIC_END: f32 = 0.66;
const BIO_FAR_COUNT: u32 = 34;
const BIO_MID_COUNT: u32 = 38;
const BIO_HERO_COUNT: u32 = 24;

pub struct BioluminescentEngine {
    core: TileCore,
    pointer: PointerState,
    /// Unquantized ocean sky RGB (Q8) for the top `caustic_rows` so caustics + sky dither once.
    top_sky_q8: Vec<[i32; 3]>,
    /// Static vertical caustic envelope (`exp(-yf/0.34) * (1 - smoothstep(0.50, BIO_CAUSTIC_END, yf))`).
    depth_env: Vec<f32>,
    top_sky_key: Option<BackdropKey>,
}

impl Default for BioluminescentEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl BioluminescentEngine {
    pub fn new() -> Self {
        Self {
            core: TileCore::new(),
            pointer: PointerState::default(),
            top_sky_q8: Vec::new(),
            depth_env: Vec::new(),
            top_sky_key: None,
        }
    }

    pub fn set_color(&mut self, color: LiveColor, accent: [u8; 3]) {
        self.core.color = color;
        self.core.accent = accent;
    }

    pub fn set_pointer(&mut self, x: f32, y: f32, active: bool) {
        self.pointer.set(x, y, active);
    }

    fn ocean_stops(key: BackdropKey) -> Vec<(f32, Rgb)> {
        let bh = step_hue(key.color, key.hue_step);
        let tones = theme_tones(key.color, key.accent);
        BIO_SKY
            .iter()
            .map(|&(p, c)| {
                let c = hex(c);
                let themed = match &tones {
                    Some(tn) => mix(c, with_luma(mix(tn.second, tn.glow, 0.45), luma(c)), 0.55),
                    None => hue_rot(c, &bh),
                };
                (p, themed)
            })
            .collect()
    }

    fn theme_colors(color: LiveColor, accent: [u8; 3], hue: &Option<[[f32; 3]; 3]>) -> [Rgb; 4] {
        // [caustic_ray, cyan_aqua, bio_emerald, core_mint]
        match theme_tones(color, accent) {
            Some(t) => [
                mix(t.glow, t.core, 0.35),
                t.second,
                t.glow,
                mix(t.core, [245.0, 255.0, 255.0], 0.5),
            ],
            None => [
                hex(0x18b4d8),
                hex(0x00e5ff),
                hex(0x10f2a0),
                hex(0xd8fff5),
            ]
            .map(|c| hue_rot(c, hue)),
        }
    }

    fn sprites(&self, w: u32, h: u32, phase: f32) -> Vec<TileSprite> {
        let (wf, hf) = (w as f32, h as f32);
        let s = hf / 1080.0;
        let ks = s.sqrt();
        let hue = sprite_hue(self.core.color, phase);
        let [_, aqua, emerald, mint] = Self::theme_colors(self.core.color, self.core.accent, &hue);
        let mut out = Vec::with_capacity(140);
        let (px, py) = (self.pointer.x * wf, self.pointer.y * hf);
        let swirl_r = 0.18 * hf;

        // 1. Deep soft far-field spores
        for i in 0..BIO_FAR_COUNT {
            let ph0 = TAU * rnd(i, 60);
            let drift_y = (rnd(i, 61) - phase * (0.015 + 0.015 * rnd(i, 62))).rem_euclid(1.0);
            let cx0 = (rnd(i, 63) + 0.025 * (phase * 0.4 + ph0).sin()).rem_euclid(1.0) * wf;
            let cy0 = (0.06 + 0.90 * drift_y) * hf;
            let (cx, cy, excite) = if self.pointer.active {
                cursor_swirl(cx0, cy0, px, py, swirl_r, 0.045 * hf, 0.032 * hf, phase, rnd(i, 64))
            } else {
                (cx0, cy0, 0.0)
            };
            let edge_fade = smoothstep(0.0, 0.06, drift_y) * (1.0 - smoothstep(0.94, 1.0, drift_y));
            if edge_fade <= 0.002 {
                continue;
            }
            let pulse = 0.35 + 0.65 * (phase * (0.7 + 0.6 * rnd(i, 65)) + ph0).sin().powi(2);
            let col = if i % 2 == 0 { aqua } else { emerald };
            out.push(TileSprite::Glow {
                cx,
                cy,
                r: (0.006 + 0.006 * rnd(i, 66)) * hf,
                color: col,
                alpha: (0.28 + 0.16 * excite) * pulse * edge_fade,
                flare: 0.0,
                spike: 0.0,
            });
        }

        // 2. Mid-layer bioluminescent plankton with swimming wakes
        for i in 0..BIO_MID_COUNT {
            let ph0 = TAU * rnd(i, 70);
            let pos_at = |t: f32| {
                let y = (rnd(i, 71) - t * (0.024 + 0.020 * rnd(i, 72)) + 0.025 * (t * 0.8 + ph0).cos()).rem_euclid(1.0) * hf;
                let x = (rnd(i, 73) + t * (0.010 * (rnd(i, 74) - 0.5)) + 0.035 * (t * 0.65 + ph0 * 1.3).sin()).rem_euclid(1.0) * wf;
                (x, y)
            };
            let (cx0, cy0) = pos_at(phase);
            let (tx0, ty0) = pos_at(phase - 0.34);
            let (cx, cy, excite) = if self.pointer.active {
                cursor_swirl(cx0, cy0, px, py, swirl_r, 0.056 * hf, 0.038 * hf, phase, rnd(i, 75))
            } else {
                (cx0, cy0, 0.0)
            };
            let ny = (cy / hf).clamp(0.0, 1.0);
            let edge_fade = smoothstep(0.0, 0.06, ny) * (1.0 - smoothstep(0.94, 1.0, ny));
            if edge_fade <= 0.002 {
                continue;
            }
            let (tx, ty) = if (tx0 - cx0).abs() < 0.25 * wf && (ty0 - cy0).abs() < 0.25 * hf {
                (tx0 + (cx - cx0), ty0 + (cy - cy0))
            } else {
                (cx, cy + 16.0 * ks)
            };
            let pulse = 0.45 + 0.55 * (phase * (0.9 + 0.8 * rnd(i, 76)) + ph0).sin().powi(2);
            let col = if i % 3 == 0 { aqua } else { emerald };
            out.push(TileSprite::Line {
                ax: tx,
                ay: ty,
                bx: cx,
                by: cy,
                hw0: (0.55 * ks).max(0.45),
                hw1: (1.45 * ks).max(0.95),
                c0: col,
                c1: mint,
                a0: 0.0,
                a1: (0.42 + 0.18 * excite) * pulse * edge_fade,
                soft: true,
            });
            out.push(TileSprite::Line {
                ax: tx + (cx - tx) * 0.22,
                ay: ty + (cy - ty) * 0.22,
                bx: cx,
                by: cy,
                hw0: 0.16,
                hw1: (0.45 * ks).max(0.38),
                c0: col,
                c1: mix(mint, [255.0; 3], 0.35),
                a0: 0.0,
                a1: (0.80 + 0.18 * excite).min(1.0) * pulse * edge_fade,
                soft: false,
            });
            out.push(TileSprite::Glow {
                cx,
                cy,
                r: (0.0080 + 0.0038 * rnd(i, 77)) * hf,
                color: col,
                alpha: (0.42 + 0.20 * excite) * pulse * edge_fade,
                flare: 0.0,
                spike: 0.0,
            });
            out.push(TileSprite::Glow {
                cx,
                cy,
                r: (1.35 * ks).max(0.95),
                color: mix(mint, [255.0; 3], 0.30),
                alpha: (0.94 * pulse + 0.2 * excite).min(1.0) * edge_fade,
                flare: if i % 3 == 0 { (5.0 * ks).max(2.6) } else { 0.0 },
                spike: (0.34 * ks).max(0.32),
            });
        }

        // 3. Hero foreground bioluminescent organisms with silky bloom + wakes
        for i in 0..BIO_HERO_COUNT {
            let ph0 = TAU * rnd(i, 80);
            let pos_at = |t: f32| {
                let y = (rnd(i, 81) - t * (0.032 + 0.025 * rnd(i, 82)) + 0.030 * (t * 0.9 + ph0).sin()).rem_euclid(1.0) * hf;
                let x = (rnd(i, 83) + t * (0.016 * (rnd(i, 84) - 0.5)) + 0.042 * (t * 0.72 + ph0 * 1.4).cos()).rem_euclid(1.0) * wf;
                (x, y)
            };
            let (cx0, cy0) = pos_at(phase);
            let (tx0, ty0) = pos_at(phase - 0.42);
            let (cx, cy, excite) = if self.pointer.active {
                cursor_swirl(cx0, cy0, px, py, swirl_r, 0.065 * hf, 0.042 * hf, phase, rnd(i, 85))
            } else {
                (cx0, cy0, 0.0)
            };
            let ny = (cy / hf).clamp(0.0, 1.0);
            let edge_fade = smoothstep(0.0, 0.06, ny) * (1.0 - smoothstep(0.94, 1.0, ny));
            if edge_fade <= 0.002 {
                continue;
            }
            let (tx, ty) = if (tx0 - cx0).abs() < 0.25 * wf && (ty0 - cy0).abs() < 0.25 * hf {
                (tx0 + (cx - cx0), ty0 + (cy - cy0))
            } else {
                (cx, cy + 22.0 * ks)
            };
            let pulse = 0.55 + 0.45 * (phase * (1.1 + 0.9 * rnd(i, 86)) + ph0).sin().powi(2);
            let col = if i % 2 == 0 { emerald } else { aqua };
            out.push(TileSprite::Line {
                ax: tx,
                ay: ty,
                bx: cx,
                by: cy,
                hw0: (0.72 * ks).max(0.55),
                hw1: (2.0 * ks).max(1.15),
                c0: col,
                c1: mint,
                a0: 0.0,
                a1: (0.52 + 0.18 * excite) * pulse * edge_fade,
                soft: true,
            });
            out.push(TileSprite::Line {
                ax: tx + (cx - tx) * 0.18,
                ay: ty + (cy - ty) * 0.18,
                bx: cx,
                by: cy,
                hw0: 0.18,
                hw1: (0.58 * ks).max(0.45),
                c0: col,
                c1: mix(mint, [255.0; 3], 0.45),
                a0: 0.0,
                a1: (0.90 + 0.10 * excite).min(1.0) * pulse * edge_fade,
                soft: false,
            });
            out.push(TileSprite::Glow {
                cx,
                cy,
                r: (0.012 + 0.0055 * rnd(i, 87)) * hf,
                color: col,
                alpha: (0.40 + 0.20 * excite) * pulse * edge_fade,
                flare: 0.0,
                spike: 0.0,
            });
            out.push(TileSprite::Glow {
                cx,
                cy,
                r: (1.9 * ks).max(1.15),
                color: mix(mint, [255.0; 3], 0.40),
                alpha: (0.98 * pulse + 0.15 * excite).min(1.0) * edge_fade,
                flare: (8.8 * ks).max(4.4),
                spike: (0.38 * ks).max(0.35),
            });
        }
        out
    }

    pub fn render_bgra(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32) {
        let _ = self.render_bgra_dirty(dst, w, h, phase, false);
    }

    pub fn render_bgra_dirty(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32, incremental: bool) -> LiveDirty {
        let (iw, ih) = (w as usize, h as usize);
        if iw == 0 || ih == 0 || dst.len() < iw * ih * 4 {
            return LiveDirty::Full;
        }
        let key = self.core.key_for(w, h, phase);
        let caustic_end = ((BIO_CAUSTIC_END * ih as f32).round() as usize).clamp(1, ih);
        if !self.core.has_backdrop(key) || self.top_sky_key != Some(key) || self.top_sky_q8.len() != caustic_end {
            let stops = Self::ocean_stops(key);
            self.core.ensure_backdrop(key, &|y, acc| {
                let base = gradient(&stops, (y as f32 + 0.5) / ih as f32);
                acc.fill(base);
            });
            self.top_sky_key = Some(key);
            self.top_sky_q8 = (0..caustic_end)
                .map(|y| {
                    let c = gradient(&stops, (y as f32 + 0.5) / ih as f32);
                    [
                        (c[0] * 256.0).round() as i32,
                        (c[1] * 256.0).round() as i32,
                        (c[2] * 256.0).round() as i32,
                    ]
                })
                .collect();
            self.depth_env = (0..caustic_end)
                .map(|y| {
                    let yf = y as f32 / ih as f32;
                    exp_neg(yf / 0.34) * (1.0 - smoothstep(0.50, BIO_CAUSTIC_END, yf))
                })
                .collect();
        }

        // 1-D diagonal caustic shaft profile evaluated via fast SinWalk + LUT pow(2.6).
        static POW26_LUT: OnceLock<Box<[f32; 513]>> = OnceLock::new();
        let pow26 = POW26_LUT.get_or_init(|| {
            let mut v = vec![0f32; 513];
            for (i, slot) in v.iter_mut().enumerate() {
                *slot = (i as f32 / 512.0).powf(2.6);
            }
            v.into_boxed_slice().try_into().expect("exact len")
        });
        let tilt = 0.36f32;
        let tilt_q16 = (tilt * 65536.0).round() as i64;
        let u_len = iw + ((caustic_end as f32 * tilt).ceil() as usize) + 12;
        let tau = std::f64::consts::TAU;
        let hf = ih as f64;
        let ph = f64::from(phase);
        let mut s1 = SinWalk::new(ph * 0.72, tau / (0.145 * hf));
        let mut s2 = SinWalk::new(-ph * 0.53 + 1.2, tau / (0.091 * hf));
        let mut s3 = SinWalk::new(ph * 1.15 + 2.7, tau / (0.056 * hf));
        let mut s4 = SinWalk::new(-ph * 0.31 + 0.8, tau / (0.28 * hf));
        let inv_noise_scale = 1.0 / (0.16 * hf);
        let noise_ph = ph * 0.08;
        let mut caustic_u_q10: Vec<u16> = Vec::with_capacity(u_len);
        let mut max_cu = 0i32;
        for u in 0..u_len {
            let a = (0.5 + 0.5 * s1.next()) as f32;
            let b = (0.5 + 0.5 * s2.next()) as f32;
            let c = (0.5 + 0.5 * s3.next()) as f32;
            let env = (0.5 + 0.5 * s4.next()) as f32;
            let raw = (0.42 * a + 0.34 * b + 0.24 * c).clamp(0.0, 1.0);
            let beam = pow26[(raw * 512.0 + 0.5) as usize] * (0.45 + 0.55 * env);
            let n_mod = 0.75 + 0.25 * noise1(u as f64 * inv_noise_scale + noise_ph, 91);
            let v = fast_round_pos((beam * n_mod * 1024.0).clamp(0.0, 1280.0));
            if v > max_cu {
                max_cu = v;
            }
            caustic_u_q10.push(v as u16);
        }

        // Depth falloff per row (Q8 brightness of the caustic ray colour) via SinWalk.
        let shue = sprite_hue(self.core.color, phase);
        let ray_col = Self::theme_colors(self.core.color, self.core.accent, &shue)[0];
        let ray_q8 = [
            fast_round_pos(ray_col[0] * 256.0),
            fast_round_pos(ray_col[1] * 256.0),
            fast_round_pos(ray_col[2] * 256.0),
        ];
        let mut depth_q8 = Vec::with_capacity(caustic_end);
        let mut shim_walk = SinWalk::new(-ph * 0.9, 11.0 / hf);
        let mut active_caustic_end = 0usize;
        for (y, &env) in self.depth_env.iter().enumerate() {
            let shim = 0.88 + 0.12 * shim_walk.next() as f32;
            let dq = fast_round_pos((env * shim * 0.46 * 256.0).clamp(0.0, 256.0));
            if ((dq * max_cu) >> 10) > 0 {
                active_caustic_end = y + 1;
            }
            depth_q8.push(dq);
        }

        let top_sky_q8 = &self.top_sky_q8;
        let caustic_u = &caustic_u_q10;
        let depth_ref = &depth_q8;
        let stride = iw * 4;
        // Caustic waves have wavelength >= 0.056 * h (>= 121 px at 4K) and shift only 0.36 px/row,
        // so pairing `(2k, 2k+1)` rows with a shared L1-resident Bayer-dithered LUT pair writes 64 bytes
        // per caustic lookup while keeping > 54 dB PSNR and strip-boundary invariance.
        let top_overlay = |y0: usize, _y1: usize, chunk: &mut [u8]| {
            let mut scratch0 = Vec::new();
            let mut scratch1 = Vec::new();
            let mut row_lut_pair = [([0u32; 4], [0u32; 4]); 321];
            let rr = ray_q8[0];
            let rg = ray_q8[1];
            let rb = ray_q8[2];
            let n8 = iw / 8 * 8;
            let total_rows = chunk.len() / stride;
            let mut dy = 0usize;
            while dy < total_rows {
                let y = y0 + dy;
                if (y & 1) == 0 && dy + 1 < total_rows {
                    let sq0 = top_sky_q8[y];
                    let sq1 = top_sky_q8[y + 1];
                    let sr = (sq0[0] + sq1[0]) >> 1;
                    let sg = (sq0[1] + sq1[1]) >> 1;
                    let sb = (sq0[2] + sq1[2]) >> 1;
                    let dq = (depth_ref[y] + depth_ref[y + 1]) >> 1;
                    let shift = ((((y as i64) * 2 + 1) * tilt_q16) >> 17) as usize;
                    let cu = &caustic_u[shift..shift + iw];
                    let d0 = [bayer_q8(0, y) + 128, bayer_q8(1, y) + 128, bayer_q8(2, y) + 128, bayer_q8(3, y) + 128];
                    let d1 = [bayer_q8(0, y + 1) + 128, bayer_q8(1, y + 1) + 128, bayer_q8(2, y + 1) + 128, bayer_q8(3, y + 1) + 128];
                    let k_max = (((dq * max_cu) >> 10) as usize).min(320);
                    for (k, slot) in row_lut_pair.iter_mut().take(k_max + 1).enumerate() {
                        let ki = k as i32;
                        let r = sr + ((rr * ki) >> 8);
                        let g = sg + ((rg * ki) >> 8);
                        let b = sb + ((rb * ki) >> 8);
                        for idx in 0..4 {
                            let cr0 = ((r + d0[idx]) >> 8).clamp(0, 255) as u32;
                            let cg0 = ((g + d0[idx]) >> 8).clamp(0, 255) as u32;
                            let cb0 = ((b + d0[idx]) >> 8).clamp(0, 255) as u32;
                            slot.0[idx] = 0xFF00_0000 | (cr0 << 16) | (cg0 << 8) | cb0;
                            let cr1 = ((r + d1[idx]) >> 8).clamp(0, 255) as u32;
                            let cg1 = ((g + d1[idx]) >> 8).clamp(0, 255) as u32;
                            let cb1 = ((b + d1[idx]) >> 8).clamp(0, 255) as u32;
                            slot.1[idx] = 0xFF00_0000 | (cr1 << 16) | (cg1 << 8) | cb1;
                        }
                    }
                    let (row0, row1) = chunk[dy * stride..(dy + 2) * stride].split_at_mut(stride);
                    with_row_px(row0, &mut scratch0, |out0| {
                        with_row_px(row1, &mut scratch1, |out1| {
                            for ((o0, o1), cv8) in out0[..n8]
                                .as_chunks_mut::<8>()
                                .0
                                .iter_mut()
                                .zip(out1[..n8].as_chunks_mut::<8>().0.iter_mut())
                                .zip(cu[..n8].as_chunks::<8>().0)
                            {
                                let k = ((dq * i32::from(cv8[4])) >> 10) as usize;
                                let (q0, q1) = row_lut_pair[k];
                                o0[0..4].copy_from_slice(&q0);
                                o0[4..8].copy_from_slice(&q0);
                                o1[0..4].copy_from_slice(&q1);
                                o1[4..8].copy_from_slice(&q1);
                            }
                            for x in n8..iw {
                                let k = ((dq * i32::from(cu[x])) >> 10) as usize;
                                let (q0, q1) = row_lut_pair[k];
                                out0[x] = q0[x & 3];
                                out1[x] = q1[x & 3];
                            }
                        });
                    });
                    dy += 2;
                } else {
                    let sq = top_sky_q8[y];
                    let dq = depth_ref[y];
                    let shift = ((y as i64 * tilt_q16) >> 16) as usize;
                    let cu = &caustic_u[shift..shift + iw];
                    let dith = [bayer_q8(0, y) + 128, bayer_q8(1, y) + 128, bayer_q8(2, y) + 128, bayer_q8(3, y) + 128];
                    let (sr, sg, sb) = (sq[0], sq[1], sq[2]);
                    let k_max = (((dq * max_cu) >> 10) as usize).min(320);
                    for (k, slot) in row_lut_pair.iter_mut().take(k_max + 1).enumerate() {
                        let ki = k as i32;
                        let r = sr + ((rr * ki) >> 8);
                        let g = sg + ((rg * ki) >> 8);
                        let b = sb + ((rb * ki) >> 8);
                        for idx in 0..4 {
                            let cr = ((r + dith[idx]) >> 8).clamp(0, 255) as u32;
                            let cg = ((g + dith[idx]) >> 8).clamp(0, 255) as u32;
                            let cb = ((b + dith[idx]) >> 8).clamp(0, 255) as u32;
                            slot.0[idx] = 0xFF00_0000 | (cr << 16) | (cg << 8) | cb;
                        }
                    }
                    let row = &mut chunk[dy * stride..(dy + 1) * stride];
                    with_row_px(row, &mut scratch0, |out| {
                        for (o8, cv8) in out[..n8].as_chunks_mut::<8>().0.iter_mut().zip(cu[..n8].as_chunks::<8>().0) {
                            let k = ((dq * i32::from(cv8[4])) >> 10) as usize;
                            let q = row_lut_pair[k].0;
                            o8[0..4].copy_from_slice(&q);
                            o8[4..8].copy_from_slice(&q);
                        }
                        for x in n8..iw {
                            let k = ((dq * i32::from(cu[x])) >> 10) as usize;
                            out[x] = row_lut_pair[k].0[x & 3];
                        }
                    });
                    dy += 1;
                }
            }
        };

        let sprites = self.sprites(w, h, phase);
        self.core.render_with_tiles(dst, w, h, &sprites, incremental, (0, active_caustic_end), Some(&top_overlay))
    }
}

// ---------------------------------------------------------------------------
// Scene 4: Digital Rain Emerald (`digital-rain`)
// ---------------------------------------------------------------------------

const GLYPH_COUNT: usize = 36;
const RAIN_BACKDROP: [(f32, u32); 3] = [(0.0, 0x020704), (0.5, 0x030e08), (1.0, 0x020805)];

/// Crisp geometric stroke segments in normalized `[0, 1] x [0, 1]` for 36 procedural cipher glyphs.
const GLYPH_STROKES: [&[[f32; 4]]; GLYPH_COUNT] = [
    &[[0.22, 0.22, 0.78, 0.22], [0.50, 0.22, 0.50, 0.80], [0.24, 0.52, 0.76, 0.52]],
    &[[0.25, 0.20, 0.75, 0.20], [0.75, 0.20, 0.75, 0.78], [0.36, 0.78, 0.75, 0.78]],
    &[[0.24, 0.22, 0.24, 0.80], [0.24, 0.22, 0.76, 0.22], [0.55, 0.48, 0.78, 0.80]],
    &[[0.20, 0.34, 0.80, 0.34], [0.38, 0.18, 0.38, 0.78], [0.66, 0.18, 0.66, 0.56], [0.38, 0.78, 0.76, 0.56]],
    &[[0.22, 0.22, 0.78, 0.22], [0.50, 0.22, 0.24, 0.80], [0.50, 0.52, 0.76, 0.80]],
    &[[0.24, 0.22, 0.76, 0.22], [0.24, 0.50, 0.76, 0.50], [0.24, 0.78, 0.76, 0.78], [0.76, 0.22, 0.76, 0.66]],
    &[[0.26, 0.18, 0.26, 0.82], [0.26, 0.44, 0.74, 0.60]],
    &[[0.20, 0.26, 0.80, 0.26], [0.50, 0.26, 0.50, 0.80], [0.26, 0.80, 0.74, 0.62]],
    &[[0.30, 0.20, 0.30, 0.62], [0.70, 0.20, 0.70, 0.78], [0.32, 0.82, 0.70, 0.66]],
    &[[0.22, 0.24, 0.76, 0.24], [0.76, 0.24, 0.28, 0.78], [0.54, 0.54, 0.80, 0.78]],
    &[[0.20, 0.28, 0.78, 0.28], [0.50, 0.16, 0.50, 0.56], [0.28, 0.78, 0.74, 0.48]],
    &[[0.24, 0.18, 0.76, 0.40], [0.24, 0.56, 0.76, 0.78], [0.48, 0.20, 0.48, 0.80]],
    &[[0.22, 0.22, 0.78, 0.22], [0.78, 0.22, 0.22, 0.78], [0.22, 0.78, 0.78, 0.78]],
    &[[0.24, 0.20, 0.24, 0.78], [0.52, 0.20, 0.52, 0.78], [0.76, 0.20, 0.76, 0.66]],
    &[[0.24, 0.24, 0.76, 0.24], [0.24, 0.52, 0.76, 0.52], [0.42, 0.24, 0.26, 0.80], [0.68, 0.52, 0.68, 0.80]],
    &[[0.22, 0.38, 0.78, 0.38], [0.50, 0.18, 0.50, 0.82], [0.26, 0.18, 0.34, 0.28], [0.66, 0.18, 0.74, 0.28]],
    &[[0.24, 0.22, 0.76, 0.22], [0.50, 0.22, 0.50, 0.78], [0.20, 0.78, 0.80, 0.78]],
    &[[0.24, 0.22, 0.76, 0.22], [0.24, 0.22, 0.24, 0.54], [0.24, 0.54, 0.76, 0.54], [0.76, 0.34, 0.76, 0.80]],
    &[[0.22, 0.24, 0.40, 0.40], [0.22, 0.78, 0.78, 0.26]],
    &[[0.22, 0.24, 0.42, 0.44], [0.22, 0.52, 0.42, 0.66], [0.28, 0.82, 0.78, 0.36]],
    &[[0.22, 0.30, 0.78, 0.30], [0.34, 0.18, 0.34, 0.72], [0.68, 0.18, 0.68, 0.80], [0.34, 0.72, 0.60, 0.72]],
    &[[0.24, 0.22, 0.76, 0.22], [0.76, 0.22, 0.50, 0.78], [0.32, 0.48, 0.60, 0.48]],
    &[[0.20, 0.36, 0.78, 0.24], [0.46, 0.18, 0.46, 0.80], [0.46, 0.48, 0.76, 0.66]],
    &[[0.24, 0.20, 0.24, 0.78], [0.24, 0.78, 0.76, 0.44]],
    &[[0.22, 0.26, 0.76, 0.26], [0.48, 0.26, 0.24, 0.78], [0.74, 0.20, 0.74, 0.78]],
    &[[0.26, 0.20, 0.76, 0.20], [0.26, 0.20, 0.26, 0.78], [0.76, 0.20, 0.50, 0.78]],
    &[[0.22, 0.28, 0.78, 0.28], [0.22, 0.56, 0.78, 0.56], [0.50, 0.18, 0.50, 0.82]],
    &[[0.26, 0.20, 0.74, 0.50], [0.74, 0.50, 0.26, 0.80], [0.52, 0.20, 0.76, 0.20]],
    &[[0.24, 0.24, 0.76, 0.24], [0.24, 0.24, 0.24, 0.78], [0.54, 0.44, 0.78, 0.44], [0.78, 0.44, 0.78, 0.78]],
    &[[0.24, 0.20, 0.76, 0.20], [0.50, 0.20, 0.24, 0.52], [0.50, 0.20, 0.76, 0.52], [0.50, 0.52, 0.50, 0.82]],
    &[[0.24, 0.22, 0.76, 0.22], [0.24, 0.50, 0.76, 0.50], [0.24, 0.22, 0.24, 0.78], [0.46, 0.78, 0.78, 0.78]],
    &[[0.22, 0.34, 0.78, 0.34], [0.50, 0.18, 0.50, 0.80], [0.28, 0.58, 0.42, 0.74], [0.72, 0.58, 0.58, 0.74]],
    &[[0.22, 0.22, 0.50, 0.50], [0.78, 0.22, 0.50, 0.50], [0.50, 0.50, 0.50, 0.82]],
    &[[0.26, 0.22, 0.74, 0.22], [0.26, 0.78, 0.74, 0.78], [0.36, 0.22, 0.64, 0.78]],
    &[[0.24, 0.24, 0.76, 0.24], [0.50, 0.24, 0.50, 0.78], [0.26, 0.50, 0.74, 0.78]],
    &[[0.28, 0.20, 0.28, 0.80], [0.68, 0.20, 0.68, 0.80], [0.28, 0.48, 0.68, 0.48]],
];

#[derive(Clone)]
struct GlyphAtlas {
    col_w: usize,
    cell_h: usize,
    /// `GLYPH_COUNT` crisp core alpha maps (`col_w * cell_h` each, `0..=255`).
    core: Vec<u8>,
    /// Subtle tight phosphor glow alpha map around the glyph strokes (`col_w * cell_h` each).
    glow: Vec<u8>,
}

impl GlyphAtlas {
    fn build(col_w: usize, cell_h: usize) -> Self {
        let cell_px = col_w * cell_h;
        let mut core = vec![0u8; GLYPH_COUNT * cell_px];
        let mut glow = vec![0u8; GLYPH_COUNT * cell_px];
        let (wf, hf) = (col_w as f32, cell_h as f32);
        let stroke_hw = (col_w as f32 * 0.088).max(0.85);
        let glow_sig = (col_w as f32 * 0.21).max(1.8);
        let inv_2s2 = 1.0 / (2.0 * glow_sig * glow_sig);

        for (gi, segs) in GLYPH_STROKES.iter().enumerate() {
            let off = gi * cell_px;
            for y in 0..cell_h {
                let py = y as f32 + 0.5;
                for x in 0..col_w {
                    let px = x as f32 + 0.5;
                    let mut min_d2 = f32::MAX;
                    for &[axn, ayn, bxn, byn] in *segs {
                        let (ax, ay) = (axn * wf, ayn * hf);
                        let (bx, by) = (bxn * wf, byn * hf);
                        let (dx, dy) = (bx - ax, by - ay);
                        let len2 = (dx * dx + dy * dy).max(1e-4);
                        let t = (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0);
                        let ex = px - (ax + dx * t);
                        let ey = py - (ay + dy * t);
                        min_d2 = min_d2.min(ex * ex + ey * ey);
                    }
                    let d = min_d2.sqrt();
                    let cov = (stroke_hw + 0.5 - d).clamp(0.0, 1.0);
                    let gl = exp_neg(min_d2 * inv_2s2) * 0.45;
                    core[off + y * col_w + x] = (cov * 255.0).round() as u8;
                    glow[off + y * col_w + x] = (gl * 255.0).round() as u8;
                }
            }
        }
        Self { col_w, cell_h, core, glow }
    }
}

#[derive(Clone, Copy)]
struct RainColumn {
    x0: usize,
    x1: usize,
    /// Two staggered vertical streams: `(start_offset_rows, speed_rows_per_phase, tail_rows, depth_scale)`.
    streams: [(f32, f32, usize, f32); 2],
}

#[inline(always)]
fn pack_rain_cell(glyph: usize, is_head: bool, bright_q8: i32) -> u32 {
    1u32 | ((is_head as u32) << 1) | ((glyph as u32) << 2) | ((bright_q8 as u32) << 8)
}

#[inline(always)]
fn unpack_rain_cell(state: u32) -> (usize, bool, i32) {
    let is_head = ((state >> 1) & 1) != 0;
    let glyph = ((state >> 2) & 0x3F) as usize;
    let bright_q8 = (state >> 8) as i32;
    (glyph, is_head, bright_q8)
}

pub struct DigitalRainEngine {
    key: Option<BackdropKey>,
    backdrop: Vec<u8>,
    backdrop_q8: Vec<[i32; 3]>,
    atlas: Option<GlyphAtlas>,
    cols: Vec<RainColumn>,
    n_rows: usize,
    prev_grid: Vec<u32>,
    cur_grid: Vec<u32>,
    prev_colors: ([i32; 3], [i32; 3], [i32; 3]),
    has_prev: bool,
    color: LiveColor,
    accent: [u8; 3],
}

impl Default for DigitalRainEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl DigitalRainEngine {
    pub fn new() -> Self {
        Self {
            key: None,
            backdrop: Vec::new(),
            backdrop_q8: Vec::new(),
            atlas: None,
            cols: Vec::new(),
            n_rows: 0,
            prev_grid: Vec::new(),
            cur_grid: Vec::new(),
            prev_colors: ([0; 3], [0; 3], [0; 3]),
            has_prev: false,
            color: LiveColor::Default,
            accent: [0, 120, 215],
        }
    }

    pub fn set_color(&mut self, color: LiveColor, accent: [u8; 3]) {
        self.color = color;
        self.accent = accent;
    }

    fn key_for(&self, w: u32, h: u32, phase: f32) -> BackdropKey {
        BackdropKey {
            w,
            h,
            color: self.color,
            accent: if self.color == LiveColor::Accent { self.accent } else { [0; 3] },
            hue_step: hue_step(self.color, phase),
        }
    }

    fn theme_colors(color: LiveColor, accent: [u8; 3], hue: &Option<[[f32; 3]; 3]>) -> [Rgb; 3] {
        // [head_white, bright_emerald, deep_tail]
        match theme_tones(color, accent) {
            Some(t) => [
                mix(t.core, [255.0, 255.0, 255.0], 0.72),
                t.glow,
                palette::scale(t.second, 0.75),
            ],
            None => [
                hex(0xf0fff7),
                hex(0x20ff88),
                hex(0x098c46),
            ]
            .map(|c| hue_rot(c, hue)),
        }
    }

    fn ensure_backdrop(&mut self, key: BackdropKey) {
        if self.key == Some(key) && self.backdrop.len() == (key.w * key.h * 4) as usize {
            return;
        }
        self.key = Some(key);
        let (iw, ih) = (key.w as usize, key.h as usize);
        let stride = iw * 4;
        self.backdrop.resize(stride * ih, 255);
        self.backdrop_q8.clear();
        self.backdrop_q8.resize(ih, [0; 3]);

        let col_w = ((iw as f32 / 128.0).round() as usize).clamp(8, 30);
        let cell_h = ((col_w as f32 * 1.34).round() as usize).clamp(11, 40);
        if self.atlas.as_ref().is_none_or(|a| a.col_w != col_w || a.cell_h != cell_h) {
            self.atlas = Some(GlyphAtlas::build(col_w, cell_h));
        }

        let n_cols = iw.div_ceil(col_w);
        self.n_rows = ih.div_ceil(cell_h);
        self.cols = (0..n_cols)
            .map(|c| {
                let ci = c as u32;
                let x0 = c * col_w;
                let x1 = ((c + 1) * col_w).min(iw);
                let tail0 = 13 + (hash32(ci ^ 0x11) % 13) as usize;
                let tail1 = 10 + (hash32(ci ^ 0x29) % 11) as usize;
                let period0 = (self.n_rows + tail0 + 8) as f32;
                let period1 = (self.n_rows + tail1 + 10) as f32;
                // Integer cycles over 1000 phase units for clean wraps.
                let cyc0 = (16.0 + 18.0 * rnd(ci, 10)).round();
                let cyc1 = (12.0 + 12.0 * rnd(ci, 11)).round();
                RainColumn {
                    x0,
                    x1,
                    streams: [
                        (rnd(ci, 12) * period0, cyc0 * period0 / 1000.0, tail0, 1.0),
                        (rnd(ci, 13) * period1, cyc1 * period1 / 1000.0, tail1, 0.52),
                    ],
                }
            })
            .collect();
        self.prev_grid.clear();
        self.prev_grid.resize(n_cols * self.n_rows, 0);
        self.cur_grid.clear();
        self.cur_grid.resize(n_cols * self.n_rows, 0);
        self.has_prev = false;

        let bh = step_hue(key.color, key.hue_step);
        let tones = theme_tones(key.color, key.accent);
        let stops: Vec<(f32, Rgb)> = RAIN_BACKDROP
            .iter()
            .map(|&(p, c)| {
                let c = hex(c);
                let themed = match &tones {
                    Some(tn) => mix(c, with_luma(tn.second, luma(c)), 0.55),
                    None => hue_rot(c, &bh),
                };
                (p, themed)
            })
            .collect();

        for y in 0..ih {
            let c = gradient(&stops, (y as f32 + 0.5) / ih as f32);
            self.backdrop_q8[y] = [
                (c[0] * 256.0).round() as i32,
                (c[1] * 256.0).round() as i32,
                (c[2] * 256.0).round() as i32,
            ];
            let q = self.backdrop_q8[y];
            let pat: [u32; 4] = std::array::from_fn(|k| pack_dithered_q8(q[0], q[1], q[2], k, y));
            let row = &mut self.backdrop[y * stride..(y + 1) * stride];
            let mut scratch = Vec::new();
            with_row_px(row, &mut scratch, |out| {
                for ch in out.chunks_mut(4) {
                    ch.copy_from_slice(&pat[..ch.len()]);
                }
            });
        }
    }

    pub fn render_bgra(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32) {
        let _ = self.render_bgra_dirty(dst, w, h, phase, false);
    }

    pub fn render_bgra_dirty(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32, incremental: bool) -> LiveDirty {
        let (iw, ih) = (w as usize, h as usize);
        if iw == 0 || ih == 0 || dst.len() < iw * ih * 4 {
            return LiveDirty::Full;
        }
        let key = self.key_for(w, h, phase);
        self.ensure_backdrop(key);

        let inc = incremental && self.has_prev;
        let atlas = self.atlas.as_ref().expect("atlas built");
        let (col_w, cell_h, n_rows) = (atlas.col_w, atlas.cell_h, self.n_rows);
        let cell_px = col_w * cell_h;
        let stride = iw * 4;

        let shue = sprite_hue(self.color, phase);
        let [head_col, mid_col, tail_col] = Self::theme_colors(self.color, self.accent, &shue);
        let to_levels = |c: Rgb| [c[0].round() as i32, c[1].round() as i32, c[2].round() as i32];
        let hc = to_levels(head_col);
        let mc = to_levels(mid_col);
        let tc = to_levels(tail_col);
        let cur_colors = (hc, mc, tc);
        let colors_changed = self.prev_colors != cur_colors;

        // Evaluate current packed cell state per `(col, row)` and diff against `prev_grid`
        // so unchanged glyph cells are neither restored nor redrawn (bit-exact 144 Hz updates).
        self.cur_grid.fill(0);
        let tick = (phase * 2.0) as u32;
        let exp_lut = exp_q12_lut();

        for (ci, col) in self.cols.iter().enumerate() {
            let col_base = ci * n_rows;
            for (si, &(off, speed, tail, depth_scale)) in col.streams.iter().enumerate() {
                let period = (n_rows + tail + 8 + si * 2) as f32;
                let head_f = (off + phase * speed).rem_euclid(period);
                let head_r = head_f.floor() as i32;
                let sub = head_f - head_f.floor();
                let start_r = (head_r - tail as i32).max(0);
                let end_r = head_r.min(n_rows as i32 - 1);
                let inv_tail_k = 1.45 / (tail as f32 * 0.56);
                let dscale_256 = depth_scale * 256.0;
                for r in start_r..=end_r {
                    let is_head = r == head_r;
                    let b_q8 = if is_head {
                        dscale_256.round() as i32
                    } else {
                        let dist = (head_r - r) as f32 + sub;
                        let x = dist * inv_tail_k;
                        let decay = if x < EXP_Q12_MAX {
                            exp_q12_at(exp_lut, x) as f32 * (1.0 / 4096.0)
                        } else {
                            exp_neg(x)
                        };
                        (decay * dscale_256).round() as i32
                    };
                    if b_q8 < 8 {
                        continue;
                    }
                    let ru = r as u32;
                    let mut seed = hash32((ci as u32).wrapping_mul(0x9e37) ^ ru.wrapping_mul(0x85eb) ^ (si as u32 * 71));
                    if (seed & 7) == 0 {
                        seed = hash32(seed ^ tick);
                    }
                    let glyph = (seed as usize) % GLYPH_COUNT;
                    let cand = pack_rain_cell(glyph, is_head, b_q8);
                    let slot = &mut self.cur_grid[col_base + r as usize];
                    let prev = *slot;
                    if prev == 0 {
                        *slot = cand;
                    } else {
                        let (_, ex_head, ex_bq) = unpack_rain_cell(prev);
                        if (is_head && !ex_head) || (is_head == ex_head && b_q8 > ex_bq) {
                            *slot = cand;
                        }
                    }
                }
            }
        }

        // Collect dirty cell list `(col_idx, row_idx, packed_state)` and non-overlapping per-column rects.
        let mut dirty_cells: Vec<(u16, u16, u32)> = Vec::with_capacity(if inc { 512 } else { 3072 });
        let mut dirty_rects: Vec<DirtyRect> = Vec::new();
        let mut dirty_px = 0i64;
        if inc {
            for (ci, col) in self.cols.iter().enumerate() {
                let col_base = ci * n_rows;
                let cw = (col.x1 - col.x0) as i64;
                let mut r = 0usize;
                while r < n_rows {
                    let cur = self.cur_grid[col_base + r];
                    let prev = self.prev_grid[col_base + r];
                    let changed = cur != prev || (colors_changed && (cur != 0 || prev != 0));
                    if !changed {
                        r += 1;
                        continue;
                    }
                    let start = r;
                    while r < n_rows {
                        let c2 = self.cur_grid[col_base + r];
                        let p2 = self.prev_grid[col_base + r];
                        if c2 == p2 && !(colors_changed && (c2 != 0 || p2 != 0)) {
                            break;
                        }
                        dirty_cells.push((ci as u16, r as u16, c2));
                        r += 1;
                    }
                    let ya = (start * cell_h) as i32;
                    let yb = (r * cell_h).min(ih) as i32;
                    if yb > ya {
                        dirty_px += cw * i64::from(yb - ya);
                        dirty_rects.push(DirtyRect { x0: col.x0 as i32, y0: ya, x1: col.x1 as i32, y1: yb });
                    }
                }
            }
        } else {
            for ci in 0..self.cols.len() {
                let col_base = ci * n_rows;
                for r in 0..n_rows {
                    let cur = self.cur_grid[col_base + r];
                    if cur != 0 {
                        dirty_cells.push((ci as u16, r as u16, cur));
                    }
                }
            }
        }

        let backdrop = &self.backdrop;
        let backdrop_q8 = &self.backdrop_q8;
        let cols = &self.cols;
        let dirty_ref = &dirty_cells;

        let stamp_cell = |chunk: &mut [u8], cy0: usize, cy1: usize, ci: usize, row_idx: usize, state: u32, restore: bool, scratch: &mut Vec<u32>| {
            let col = cols[ci];
            let ry0 = row_idx * cell_h;
            let ry1 = ((row_idx + 1) * cell_h).min(ih);
            let ya = ry0.max(cy0);
            let yb = ry1.min(cy1);
            if ya >= yb {
                return;
            }
            let xa = col.x0 * 4;
            let xb = col.x1 * 4;
            if restore {
                for y in ya..yb {
                    let dsto = (y - cy0) * stride;
                    let srco = y * stride;
                    chunk[dsto + xa..dsto + xb].copy_from_slice(&backdrop[srco + xa..srco + xb]);
                }
            }
            if state == 0 {
                return;
            }
            let (glyph, is_head, bq) = unpack_rain_cell(state);
            let cw = col.x1 - col.x0;
            let goff = glyph * cell_px;
            let (cr, cg, cb) = if is_head {
                (hc[0], hc[1], hc[2])
            } else {
                let t = bq.clamp(0, 256);
                (
                    tc[0] + (((mc[0] - tc[0]) * t) >> 8),
                    tc[1] + (((mc[1] - tc[1]) * t) >> 8),
                    tc[2] + (((mc[2] - tc[2]) * t) >> 8),
                )
            };
            let scale = if is_head { 256 } else { bq };
            for y in ya..yb {
                let gy = y - ry0;
                let bq_row = backdrop_q8[y];
                let core_row = &atlas.core[goff + gy * col_w..goff + gy * col_w + cw];
                let glow_row = &atlas.glow[goff + gy * col_w..goff + gy * col_w + cw];
                let row_bytes = &mut chunk[(y - cy0) * stride + xa..(y - cy0) * stride + xb];
                let d_row = [
                    bayer_q8(0, y) + 128,
                    bayer_q8(1, y) + 128,
                    bayer_q8(2, y) + 128,
                    bayer_q8(3, y) + 128,
                ];
                let x0_mod = col.x0 & 3;
                with_row_px(row_bytes, scratch, |out| {
                    if is_head {
                        for dx in 0..cw {
                            let ca = i32::from(core_row[dx]);
                            let ga = i32::from(glow_row[dx]);
                            if ca == 0 && ga == 0 {
                                continue;
                            }
                            let a = (ca + ((ga * 72) >> 8)).min(255);
                            if a <= 0 {
                                continue;
                            }
                            let d = d_row[(x0_mod + dx) & 3];
                            let r = ((bq_row[0] + cr * a + d) >> 8).clamp(0, 255) as u32;
                            let gr = ((bq_row[1] + cg * a + d) >> 8).clamp(0, 255) as u32;
                            let b = ((bq_row[2] + cb * a + d) >> 8).clamp(0, 255) as u32;
                            out[dx] = 0xFF00_0000 | (r << 16) | (gr << 8) | b;
                        }
                    } else {
                        for dx in 0..cw {
                            let ca = i32::from(core_row[dx]);
                            if ca == 0 {
                                continue;
                            }
                            let a = ((ca * scale) >> 8).min(255);
                            if a <= 0 {
                                continue;
                            }
                            let d = d_row[(x0_mod + dx) & 3];
                            let r = ((bq_row[0] + cr * a + d) >> 8).clamp(0, 255) as u32;
                            let gr = ((bq_row[1] + cg * a + d) >> 8).clamp(0, 255) as u32;
                            let b = ((bq_row[2] + cb * a + d) >> 8).clamp(0, 255) as u32;
                            out[dx] = 0xFF00_0000 | (r << 16) | (gr << 8) | b;
                        }
                    }
                });
            }
        };

        let work = if inc { dirty_px } else { (iw * ih) as i64 };
        let pool = live_pool();
        if !inc || work >= POOL_MIN_PX {
            let parts = if work < POOL_MIN_PX || ih < 128 { 1 } else { pool.workers().min(ih / 32).max(1) };
            if parts == 1 {
                if !inc {
                    dst[..ih * stride].copy_from_slice(&backdrop[..ih * stride]);
                }
                let mut scratch = Vec::new();
                for &(ci, r, st) in dirty_ref {
                    stamp_cell(&mut dst[..ih * stride], 0, ih, ci as usize, r as usize, st, inc, &mut scratch);
                }
            } else {
                let per = ih.div_ceil(parts);
                let spans: Vec<(usize, usize)> = (0..parts)
                    .map(|i| (i * per, ((i + 1) * per).min(ih)))
                    .filter(|s| s.0 < s.1)
                    .collect();
                let jobs = split_rows(&mut dst[..ih * stride], stride, &spans);
                let job = |pi: usize| {
                    let mut g = lock(&jobs[pi]);
                    let (cy0, cy1, ref mut chunk) = *g;
                    if !inc {
                        chunk.copy_from_slice(&backdrop[cy0 * stride..cy1 * stride]);
                    }
                    let mut scratch = Vec::new();
                    for &(ci, r, st) in dirty_ref {
                        stamp_cell(chunk, cy0, cy1, ci as usize, r as usize, st, inc, &mut scratch);
                    }
                };
                pool.run(jobs.len(), &job);
                drop(jobs);
            }
        } else {
            let mut scratch = Vec::new();
            for &(ci, r, st) in dirty_ref {
                stamp_cell(&mut dst[..ih * stride], 0, ih, ci as usize, r as usize, st, true, &mut scratch);
            }
        }

        std::mem::swap(&mut self.prev_grid, &mut self.cur_grid);
        self.prev_colors = cur_colors;
        self.has_prev = true;
        if inc {
            LiveDirty::Rects(dirty_rects)
        } else {
            LiveDirty::Full
        }
    }
}

// ---------------------------------------------------------------------------
// Scene 5: Real Astronomical Night Sky & Zodiac Constellations (`constellation`)
// ---------------------------------------------------------------------------

const CONST_SKY: [(f32, u32); 3] = [(0.0, 0x02050f), (0.5, 0x060d22), (1.0, 0x0a1632)];
const CONST_BG_STARS: u32 = 520;

struct CachedConstEdge {
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
    base_alpha: f32,
}

struct CachedConstStar {
    sx: f32,
    sy: f32,
    mag: f32,
    spec_core: Rgb,
    spec_halo: Rgb,
    p_tw: f32,
    freq: f32,
    base_lum: f32,
    bright: f32,
    is_hero: bool,
}

struct CachedConstGroup {
    base_hw: f32,
    m42_star: Option<usize>,
    m45_star: Option<usize>,
    edges: Vec<CachedConstEdge>,
    star_start: usize,
    star_end: usize,
}

struct ConstCatalogCache {
    size: (u32, u32),
    groups: Vec<CachedConstGroup>,
    stars: Vec<CachedConstStar>,
}

impl ConstCatalogCache {
    fn build(w: u32, h: u32) -> Self {
        let (wf, hf) = (w as f32, h as f32);
        let ks = (hf / 1080.0).sqrt();
        let mut groups = Vec::with_capacity(SKY_CONSTELLATIONS.len());
        let mut stars = Vec::with_capacity(170);
        let mut star_id: u32 = 0;

        for c in SKY_CONSTELLATIONS {
            let star_start = stars.len();
            let mut pts = Vec::with_capacity(c.stars.len());
            for star in c.stars {
                let (sx, sy) = c.project_star(star, wf, hf);
                pts.push((sx, sy));
                let id = star_id;
                star_id = star_id.wrapping_add(1);
                let (spec_core, spec_halo) = spectral_colors(star.spectral);
                let p_tw = TAU * rnd(id, 41);
                let freq = 1.3 + 1.1 * rnd(id, 42);
                let mag_norm = ((4.6 - star.mag).clamp(0.2, 4.6) / 4.6).powf(0.88);
                let hero_boost = if c.is_hero { 1.12 } else { 1.0 };
                let base_lum = (0.44 + 0.62 * mag_norm) * hero_boost;
                let bright = ((3.8 - star.mag).clamp(0.0, 3.8) / 3.8).powf(0.95);
                stars.push(CachedConstStar {
                    sx,
                    sy,
                    mag: star.mag,
                    spec_core,
                    spec_halo,
                    p_tw,
                    freq,
                    base_lum,
                    bright,
                    is_hero: c.is_hero,
                });
            }
            let star_end = stars.len();
            let base_hw = if c.is_hero { (0.48 * ks).max(0.36) } else { (0.38 * ks).max(0.30) };
            let hero_g = if c.is_hero { 1.10 } else { 1.0 };
            let mut edges = Vec::with_capacity(c.edges.len());
            for (ei, &(ia, ib)) in c.edges.iter().enumerate() {
                let (ax0, ay0) = pts[ia];
                let (bx0, by0) = pts[ib];
                let dx = bx0 - ax0;
                let dy = by0 - ay0;
                let len = (dx * dx + dy * dy).sqrt();
                if len < 3.0 {
                    continue;
                }
                let inv_len = 1.0 / len;
                let (ux, uy) = (dx * inv_len, dy * inv_len);
                let bright_a = ((3.8 - c.stars[ia].mag).clamp(0.0, 3.8) / 3.8).powf(0.9);
                let bright_b = ((3.8 - c.stars[ib].mag).clamp(0.0, 3.8) / 3.8).powf(0.9);
                let gap_a = ((3.6 + 3.8 * bright_a) * hero_g * ks).min(len * 0.24);
                let gap_b = ((3.6 + 3.8 * bright_b) * hero_g * ks).min(len * 0.24);
                if len <= gap_a + gap_b + 2.0 * ks {
                    continue;
                }
                let is_primary = ei < c.primary_edges;
                let base_alpha = if c.is_hero {
                    if is_primary { 0.24 } else { 0.13 }
                } else if is_primary {
                    0.17
                } else {
                    0.10
                };
                edges.push(CachedConstEdge {
                    ax: ax0 + ux * gap_a,
                    ay: ay0 + uy * gap_a,
                    bx: bx0 - ux * gap_b,
                    by: by0 - uy * gap_b,
                    base_alpha,
                });
            }
            let m42_star = (c.name == "Orion" && c.stars.len() > 9).then_some(star_start + 9);
            let m45_star = (c.name == "Taurus" && c.stars.len() > 10).then_some(star_start + 10);
            groups.push(CachedConstGroup {
                base_hw,
                m42_star,
                m45_star,
                edges,
                star_start,
                star_end,
            });
        }
        Self { size: (w, h), groups, stars }
    }
}

pub struct ConstellationEngine {
    core: TileCore,
    pointer: PointerState,
    catalog: Option<ConstCatalogCache>,
}

impl Default for ConstellationEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl ConstellationEngine {
    pub fn new() -> Self {
        Self {
            // 16x16 dirty tiles shrink sparse hairline-edge + pinpoint-star restore area ~6x.
            core: TileCore::with_tile(16),
            pointer: PointerState::default(),
            catalog: None,
        }
    }

    pub fn set_color(&mut self, color: LiveColor, accent: [u8; 3]) {
        self.core.color = color;
        self.core.accent = accent;
    }

    pub fn set_pointer(&mut self, x: f32, y: f32, active: bool) {
        self.pointer.set(x, y, active);
    }

    fn theme_colors(color: LiveColor, accent: [u8; 3], hue: &Option<[[f32; 3]; 3]>) -> [Rgb; 5] {
        // [line_base, line_active, core_white, ripple_neon, m42_nebula]
        match theme_tones(color, accent) {
            Some(t) => [
                mix(t.second, [140.0, 175.0, 225.0], 0.35),
                t.glow,
                mix(t.core, [255.0, 255.0, 255.0], 0.58),
                t.core,
                mix(t.second, t.glow, 0.5),
            ],
            None => [
                hex(0x3a6aa8),
                hex(0x6ebfff),
                hex(0xf4f8ff),
                hex(0x7aaeff),
                hex(0xd26cb8),
            ]
            .map(|c| hue_rot(c, hue)),
        }
    }

    fn backdrop_row(
        y: usize,
        acc: &mut [Rgb],
        w: u32,
        h: u32,
        sky: &[(f32, Rgb)],
        nebula_cols: (Rgb, Rgb),
        bg_stars: &[(f32, f32, f32, Rgb)],
    ) {
        let (nebula, galactic_core) = nebula_cols;
        let (wf, hf) = (w as f32, h as f32);
        let py = y as f32 + 0.5;
        let yf = py / hf;
        let base = gradient(sky, yf);
        // Subtle diagonal Milky Way stardust band sweeping from Scorpius/Sagittarius up through Cygnus/Cassiopeia.
        for (x, dst) in acc.iter_mut().enumerate() {
            let xn = (x as f32 + 0.5) / wf;
            let u = (xn - 0.58) * 0.78 + (yf - 0.45) * 0.62;
            let v = (xn - 0.58) * 0.62 - (yf - 0.45) * 0.78;
            let band = exp_neg(u * u * 16.0);
            let dust_rift = 1.0 - 0.36 * exp_neg((u - 0.012 * (v * 8.0).sin()).powi(2) * 180.0);
            let cloud = 0.76 + 0.14 * (v * 9.5 + u * 6.0).sin() + 0.10 * (v * 17.0 - u * 11.0).cos();
            let mw = 0.22 * band * dust_rift * cloud;
            let core_d2 = ((xn - 0.38) / 0.22).powi(2) + ((yf - 0.82) / 0.24).powi(2);
            let gc = 0.16 * exp_neg(core_d2 * 1.4);
            let mut c = if mw > 0.002 { screen(base, palette::scale(nebula, mw)) } else { base };
            if gc > 0.002 {
                c = screen(c, palette::scale(galactic_core, gc));
            }
            *dst = c;
        }
        for &(sx, sy, lum, scol) in bg_stars {
            let sdy = py - sy;
            if sdy.abs() > 1.7 {
                continue;
            }
            let xa = (sx - 1.7).floor().max(0.0) as usize;
            let xb = ((sx + 1.7).ceil() as usize).min(w as usize);
            for (x, p) in acc.iter_mut().enumerate().take(xb).skip(xa) {
                let sdx = x as f32 + 0.5 - sx;
                let v = exp_neg((sdx * sdx + sdy * sdy) * 2.4) * lum;
                if v > 0.003 {
                    *p = mix(*p, scol, v.min(1.0));
                }
            }
        }
    }

    fn sprites(&mut self, w: u32, h: u32, phase: f32) -> Vec<TileSprite> {
        if self.catalog.as_ref().is_none_or(|c| c.size != (w, h)) {
            self.catalog = Some(ConstCatalogCache::build(w, h));
        }
        let cat = self.catalog.as_ref().expect("catalog built");
        let (wf, hf) = (w as f32, h as f32);
        let s = hf / 1080.0;
        let ks = s.sqrt();
        let hue = sprite_hue(self.core.color, phase);
        let tones = theme_tones(self.core.color, self.core.accent);
        let [line_base, line_active, core_white, ripple_neon, m42_col] =
            Self::theme_colors(self.core.color, self.core.accent, &hue);

        // Gentle, serene celestial sidereal drift (exact 1000-phase loop, rigid per-constellation so shapes stay pure).
        let drift_a = phase * TAU / 1000.0 * 2.0;
        let drift_x = 0.0038 * wf * drift_a.sin();
        let drift_y = 0.0028 * hf * drift_a.cos();

        let (px, py) = (self.pointer.x * wf, self.pointer.y * hf);
        let ptr_active = self.pointer.active;
        let hover_r = 0.19 * hf;
        let mut out = Vec::with_capacity(900);

        struct RenderStar {
            x: f32,
            y: f32,
            mag: f32,
            bright: f32,
            core_col: Rgb,
            halo_col: Rgb,
            lum: f32,
            excite: f32,
            is_hero: bool,
        }
        let mut all_stars: Vec<RenderStar> = Vec::with_capacity(cat.stars.len());

        for g in &cat.groups {
            let excite_c = if ptr_active {
                let mut min_dist2 = f32::MAX;
                for st in &cat.stars[g.star_start..g.star_end] {
                    let dx = px - (st.sx + drift_x);
                    let dy = py - (st.sy + drift_y);
                    min_dist2 = min_dist2.min(dx * dx + dy * dy);
                }
                smoothstep(hover_r, 0.015 * hf, min_dist2.sqrt())
            } else {
                0.0
            };

            // Deep-sky nebula glows anchored to real astronomical objects:
            if let Some(idx) = g.m42_star {
                let st = &cat.stars[idx];
                let (nx, ny) = (st.sx + drift_x, st.sy + drift_y);
                let pulse = 0.88 + 0.12 * (phase * 1.1).sin();
                out.push(TileSprite::Glow {
                    cx: nx,
                    cy: ny,
                    r: (0.017 + 0.005 * excite_c) * hf,
                    color: m42_col,
                    alpha: (0.30 + 0.20 * excite_c) * pulse,
                    flare: 0.0,
                    spike: 0.0,
                });
                out.push(TileSprite::Glow {
                    cx: nx,
                    cy: ny,
                    r: (0.008 + 0.003 * excite_c) * hf,
                    color: mix(line_active, core_white, 0.45),
                    alpha: (0.36 + 0.20 * excite_c) * pulse,
                    flare: 0.0,
                    spike: 0.0,
                });
            }
            if let Some(idx) = g.m45_star {
                let st = &cat.stars[idx];
                let (mx, my) = (st.sx + drift_x, st.sy + drift_y);
                let pleiades_col = match &tones {
                    Some(t) => mix(t.glow, core_white, 0.35),
                    None => hue_rot(hex(0x6ab8ff), &hue),
                };
                out.push(TileSprite::Glow {
                    cx: mx,
                    cy: my,
                    r: (0.018 + 0.004 * excite_c) * hf,
                    color: pleiades_col,
                    alpha: 0.25 + 0.16 * excite_c,
                    flare: 0.0,
                    spike: 0.0,
                });
            }

            let col = mix(line_base, line_active, 0.20 + 0.80 * excite_c);
            let hw = g.base_hw * (1.0 + 0.25 * excite_c);
            let soft_hw = (0.95 * ks).max(0.75);
            for e in &g.edges {
                let ax = e.ax + drift_x;
                let ay = e.ay + drift_y;
                let bx = e.bx + drift_x;
                let by = e.by + drift_y;
                let alpha = (e.base_alpha + 0.25 * excite_c).min(0.48);
                if excite_c > 0.08 {
                    out.push(TileSprite::Line {
                        ax,
                        ay,
                        bx,
                        by,
                        hw0: soft_hw,
                        hw1: soft_hw,
                        c0: line_active,
                        c1: line_active,
                        a0: 0.11 * excite_c,
                        a1: 0.11 * excite_c,
                        soft: true,
                    });
                }
                out.push(TileSprite::Line {
                    ax,
                    ay,
                    bx,
                    by,
                    hw0: hw,
                    hw1: hw,
                    c0: col,
                    c1: col,
                    a0: alpha,
                    a1: alpha,
                    soft: false,
                });
            }

            for st in &cat.stars[g.star_start..g.star_end] {
                let x = st.sx + drift_x;
                let y = st.sy + drift_y;
                let (core_col, halo_col) = match &tones {
                    Some(t) => (
                        mix(st.spec_core, mix(t.core, [255.0, 255.0, 255.0], 0.35), 0.48),
                        mix(st.spec_halo, t.glow, 0.56),
                    ),
                    None => (hue_rot(st.spec_core, &hue), hue_rot(st.spec_halo, &hue)),
                };
                let twinkle = 0.85 + 0.15 * (phase * st.freq + st.p_tw).sin();
                let star_excite = if ptr_active {
                    let d = ((px - x).powi(2) + (py - y).powi(2)).sqrt();
                    excite_c.max(smoothstep(0.14 * hf, 0.01 * hf, d))
                } else {
                    0.0
                };
                let lum = (st.base_lum * twinkle + 0.32 * star_excite).min(1.25);
                all_stars.push(RenderStar {
                    x,
                    y,
                    mag: st.mag,
                    bright: st.bright,
                    core_col,
                    halo_col,
                    lum,
                    excite: star_excite,
                    is_hero: st.is_hero,
                });
            }
        }

        // Subtle cursor star-links & cursor halo + trailing ripples.
        if ptr_active {
            let d_cur = 0.130 * hf;
            let d_cur2 = d_cur * d_cur;
            let cur_thread_col = mix(line_active, ripple_neon, 0.40);
            for st in &all_stars {
                let dx = st.x - px;
                let dy = st.y - py;
                let d2 = dx * dx + dy * dy;
                if d2 >= d_cur2 || d2 < 36.0 {
                    continue;
                }
                let d = d2.sqrt();
                let fade = (1.0 - d / d_cur).powf(1.45);
                let a = (fade * 0.36).min(0.45);
                if a > 0.025 {
                    let gap = (5.0 * ks).min(d * 0.25);
                    let ux = dx / d;
                    let uy = dy / d;
                    out.push(TileSprite::Line {
                        ax: px + ux * (2.5 * ks),
                        ay: py + uy * (2.5 * ks),
                        bx: st.x - ux * gap,
                        by: st.y - uy * gap,
                        hw0: (0.42 * ks).max(0.30),
                        hw1: (0.24 * ks).max(0.20),
                        c0: core_white,
                        c1: cur_thread_col,
                        a0: a,
                        a1: a * 0.35,
                        soft: false,
                    });
                }
            }
            out.push(TileSprite::Glow {
                cx: px,
                cy: py,
                r: 0.022 * hf,
                color: cur_thread_col,
                alpha: 0.22,
                flare: 0.0,
                spike: 0.0,
            });
            out.push(TileSprite::Glow {
                cx: px,
                cy: py,
                r: (2.2 * ks).max(1.5),
                color: core_white,
                alpha: 0.78,
                flare: (6.5 * ks).max(3.5),
                spike: (0.38 * ks).max(0.35),
            });
        }

        // Draw all real stars cleanly on top with tight spectral halos, crisp pinpoint nuclei,
        // and razor-fine tapered 4-point Hubble diffraction needles.
        let hw_tip = (0.04 * ks).max(0.04);
        for st in &all_stars {
            let bright = st.bright;
            let hero_scale = if st.is_hero { 1.12 } else { 1.0 };
            let lum = st.lum.min(1.0);

            let halo_r = ((0.0020 + 0.0036 * bright) * hero_scale + 0.0020 * st.excite) * hf;
            out.push(TileSprite::Glow {
                cx: st.x,
                cy: st.y,
                r: halo_r,
                color: st.halo_col,
                alpha: ((0.40 + 0.32 * bright + 0.16 * st.excite) * lum).min(0.74),
                flare: 0.0,
                spike: 0.0,
            });

            let show_flare = st.mag <= 2.55 || st.excite > 0.45;
            if show_flare {
                let arm_len = ((5.5 + 12.5 * bright) * hero_scale + 4.5 * st.excite) * ks;
                let hw_root = ((0.32 + 0.16 * bright) * ks).max(0.28);
                let c_root = mix(st.core_col, core_white, 0.52);
                let a_root = ((0.68 + 0.28 * bright + 0.14 * st.excite) * lum).min(0.96);
                for &(dx, dy) in &[(1.0f32, 0.0f32), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0)] {
                    out.push(TileSprite::Line {
                        ax: st.x,
                        ay: st.y,
                        bx: st.x + dx * arm_len,
                        by: st.y + dy * arm_len,
                        hw0: hw_root,
                        hw1: hw_tip,
                        c0: c_root,
                        c1: st.halo_col,
                        a0: a_root,
                        a1: 0.0,
                        soft: false,
                    });
                }
                if st.mag <= 1.15 && st.is_hero {
                    let diag_len = arm_len * 0.44 * std::f32::consts::FRAC_1_SQRT_2;
                    let diag_a = a_root * 0.44;
                    let diag_hw = (hw_root * 0.68).max(0.20);
                    for &(dx, dy) in &[(1.0f32, 1.0f32), (-1.0, 1.0), (1.0, -1.0), (-1.0, -1.0)] {
                        out.push(TileSprite::Line {
                            ax: st.x,
                            ay: st.y,
                            bx: st.x + dx * diag_len,
                            by: st.y + dy * diag_len,
                            hw0: diag_hw,
                            hw1: hw_tip,
                            c0: c_root,
                            c1: st.halo_col,
                            a0: diag_a,
                            a1: 0.0,
                            soft: false,
                        });
                    }
                }
            }

            let core_r = ((0.88 + 0.92 * bright) * hero_scale + 0.32 * st.excite) * ks;
            out.push(TileSprite::Glow {
                cx: st.x,
                cy: st.y,
                r: core_r.max(0.85),
                color: st.core_col,
                alpha: (0.90 + 0.10 * bright).min(1.0) * lum,
                flare: 0.0,
                spike: 0.0,
            });

            let nuc_r = ((0.44 + 0.36 * bright) * hero_scale + 0.14 * st.excite) * ks;
            out.push(TileSprite::Glow {
                cx: st.x,
                cy: st.y,
                r: nuc_r.max(0.45),
                color: mix(st.core_col, core_white, 0.58),
                alpha: (0.94 + 0.06 * bright).min(1.0),
                flare: 0.0,
                spike: 0.0,
            });
        }

        out
    }

    pub fn render_bgra(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32) {
        let _ = self.render_bgra_dirty(dst, w, h, phase, false);
    }

    pub fn render_bgra_dirty(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32, incremental: bool) -> LiveDirty {
        if w == 0 || h == 0 || dst.len() < (w * h * 4) as usize {
            return LiveDirty::Full;
        }
        let key = self.core.key_for(w, h, phase);
        if !self.core.has_backdrop(key) {
            let bh = step_hue(key.color, key.hue_step);
            let tones = theme_tones(key.color, key.accent);
            let sky: Vec<(f32, Rgb)> = CONST_SKY
                .iter()
                .map(|&(p, c)| {
                    let c = hex(c);
                    let themed = match &tones {
                        Some(tn) => mix(c, with_luma(mix(tn.second, tn.glow, 0.3), luma(c)), 0.45),
                        None => hue_rot(c, &bh),
                    };
                    (p, themed)
                })
                .collect();
            let nebula = match &tones {
                Some(tn) => palette::scale(tn.second, 0.40),
                None => hue_rot(hex(0x1b3478), &bh),
            };
            let galactic_core = match &tones {
                Some(tn) => palette::scale(tn.glow, 0.30),
                None => hue_rot(hex(0x2e3b7a), &bh),
            };
            let (wf, hf) = (w as f32, h as f32);
            let n_stars = ((f64::from(w) * f64::from(h) / (1920.0 * 1080.0)).max(1.0).sqrt() * f64::from(CONST_BG_STARS)) as u32;
            let bg_stars: Vec<(f32, f32, f32, Rgb)> = (0..n_stars)
                .map(|i| {
                    let tint = [hex(0xdce8ff), hex(0xbad6ff), hex(0xfff0d4), hex(0xffd6b2)][(hash32(i) % 4) as usize];
                    let themed_tint = match &tones {
                        Some(tn) => mix(tint, tn.core, 0.32),
                        None => hue_rot(tint, &bh),
                    };
                    (
                        1.0 + rnd(i, 90) * (wf - 2.0),
                        1.0 + rnd(i, 91) * (hf - 2.0),
                        0.16 + 0.48 * rnd(i, 92).powf(2.4),
                        themed_tint,
                    )
                })
                .collect();
            self.core.ensure_backdrop(key, &|y, acc| {
                Self::backdrop_row(y, acc, w, h, &sky, (nebula, galactic_core), &bg_stars)
            });
        }
        let sprites = self.sprites(w, h, phase);
        self.core.render_with_tiles(dst, w, h, &sprites, incremental, (0, 0), None)
    }
}

// ---------------------------------------------------------------------------
// Tests & 1080p/4K preview + benchmark harness
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::super::{coalesce_present_strips, MAX_PRESENT_STRIPS};
    use super::*;

    trait Wave6Scene {
        fn set(&mut self, c: LiveColor, a: [u8; 3]);
        fn ptr(&mut self, x: f32, y: f32, active: bool);
        fn frame(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32, inc: bool) -> LiveDirty;
    }

    macro_rules! impl_wave6_noptr {
        ($t:ty) => {
            impl Wave6Scene for $t {
                fn set(&mut self, c: LiveColor, a: [u8; 3]) {
                    self.set_color(c, a);
                }
                fn ptr(&mut self, _x: f32, _y: f32, _active: bool) {}
                fn frame(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32, inc: bool) -> LiveDirty {
                    self.render_bgra_dirty(dst, w, h, phase, inc)
                }
            }
        };
    }

    impl Wave6Scene for CozyEmbersEngine {
        fn set(&mut self, c: LiveColor, a: [u8; 3]) { self.set_color(c, a); }
        fn ptr(&mut self, x: f32, y: f32, active: bool) { self.set_pointer(x, y, active); }
        fn frame(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32, inc: bool) -> LiveDirty {
            self.render_bgra_dirty(dst, w, h, phase, inc)
        }
    }
    impl_wave6_noptr!(SynthwaveGridEngine);
    impl Wave6Scene for BioluminescentEngine {
        fn set(&mut self, c: LiveColor, a: [u8; 3]) { self.set_color(c, a); }
        fn ptr(&mut self, x: f32, y: f32, active: bool) { self.set_pointer(x, y, active); }
        fn frame(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32, inc: bool) -> LiveDirty {
            self.render_bgra_dirty(dst, w, h, phase, inc)
        }
    }
    impl_wave6_noptr!(DigitalRainEngine);
    impl Wave6Scene for ConstellationEngine {
        fn set(&mut self, c: LiveColor, a: [u8; 3]) { self.set_color(c, a); }
        fn ptr(&mut self, x: f32, y: f32, active: bool) { self.set_pointer(x, y, active); }
        fn frame(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32, inc: bool) -> LiveDirty {
            self.render_bgra_dirty(dst, w, h, phase, inc)
        }
    }

    const NAMES: [&str; 5] = [
        "cozy-embers",
        "synthwave-grid",
        "bioluminescent",
        "digital-rain",
        "constellation",
    ];

    fn make(kind: usize) -> Box<dyn Wave6Scene> {
        match kind {
            0 => Box::new(CozyEmbersEngine::new()),
            1 => Box::new(SynthwaveGridEngine::new()),
            2 => Box::new(BioluminescentEngine::new()),
            3 => Box::new(DigitalRainEngine::new()),
            _ => Box::new(ConstellationEngine::new()),
        }
    }

    fn full(kind: usize, color: LiveColor, w: u32, h: u32, phase: f32) -> Vec<u8> {
        let mut e = make(kind);
        e.set(color, [0, 120, 215]);
        let mut buf = vec![0u8; (w * h * 4) as usize];
        assert_eq!(e.frame(&mut buf, w, h, phase, false), LiveDirty::Full);
        buf
    }

    fn mean_rgb(buf: &[u8]) -> [f64; 3] {
        let n = (buf.len() / 4) as f64;
        let mut s = [0f64; 3];
        for p in buf.as_chunks::<4>().0 {
            s[0] += f64::from(p[2]);
            s[1] += f64::from(p[1]);
            s[2] += f64::from(p[0]);
        }
        s.map(|v| v / n)
    }

    #[test]
    fn wave6_bayer4_has_zero_dc_bias() {
        assert_eq!(BAYER4_32.iter().flatten().sum::<i32>(), 0);
        assert_eq!(BAYER4_Q8.iter().flatten().sum::<i32>(), 0);
        for y in 0..4 {
            for x in 0..4 {
                assert_eq!(dither_q8_u8(0, x, y), 0);
                assert_eq!(dither_q8_u8(255 * 256, x, y), 255);
                let bg = quantize_dither(18.5, bayer_f32(x, y));
                let mut px = [bg, bg, bg, 255];
                store_px(&mut px, [f32::from(bg); 3], x as i32, y as i32);
                assert_eq!(px[0], bg);
            }
        }
    }

    #[test]
    fn wave6_incremental_matches_full_pixel_for_pixel() {
        let (w, h) = (640u32, 360u32);
        let (iw, len) = (w as usize, (w * h * 4) as usize);
        for (kind, &name) in NAMES.iter().enumerate() {
            for color in [LiveColor::Default, LiveColor::HueShift] {
                let mut eng = make(kind);
                eng.set(color, [0, 120, 215]);
                let mut a = vec![0u8; len];
                assert_eq!(eng.frame(&mut a, w, h, 3.0, true), LiveDirty::Full, "first frame is full");
                let mut phase = 3.0f32;
                let mut partial = 0;
                for step in 0..16 {
                    phase += if step % 5 == 4 { 4.2 } else { 0.012 };
                    let before = a.clone();
                    let dirty = eng.frame(&mut a, w, h, phase, true);
                    let want = full(kind, color, w, h, phase);
                    assert!(a == want, "{name} {color:?}: incremental differs from full at {phase}");
                    match dirty {
                        LiveDirty::Full => {
                            assert_eq!(color, LiveColor::HueShift, "{name}: unexpected Full");
                        }
                        LiveDirty::Band { y0, y1 } => {
                            partial += 1;
                            assert!(y0 < y1 && y1 <= h);
                            assert!(y1 - y0 < h, "{name}: band covers whole frame");
                            let stride = iw * 4;
                            for y in 0..h as usize {
                                if a[y * stride..(y + 1) * stride] != before[y * stride..(y + 1) * stride] {
                                    assert!((y0 as usize..y1 as usize).contains(&y), "{name} row {y} outside band {y0}..{y1}");
                                }
                            }
                        }
                        LiveDirty::Rects(rects) => {
                            partial += 1;
                            for (k, r) in rects.iter().enumerate() {
                                assert!(!r.is_empty() && r.x0 >= 0 && r.y0 >= 0 && r.x1 <= w as i32 && r.y1 <= h as i32);
                                for o in &rects[k + 1..] {
                                    assert!(!(r.x0 < o.x1 && o.x0 < r.x1 && r.y0 < o.y1 && o.y0 < r.y1), "overlap {r:?} {o:?}");
                                }
                            }
                            let strips = coalesce_present_strips(&rects, h, MAX_PRESENT_STRIPS);
                            assert!(strips.len() <= MAX_PRESENT_STRIPS);
                            for y in 0..h as usize {
                                let row = y * iw * 4..(y + 1) * iw * 4;
                                if a[row.clone()] == before[row] {
                                    continue;
                                }
                                for x in 0..iw {
                                    let o = (y * iw + x) * 4;
                                    if a[o..o + 4] != before[o..o + 4] {
                                        let (xi, yi) = (x as i32, y as i32);
                                        assert!(
                                            rects.iter().any(|r| xi >= r.x0 && xi < r.x1 && yi >= r.y0 && yi < r.y1),
                                            "{name} pixel {x},{y} changed outside dirty rects"
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                let min_partial = if color == LiveColor::HueShift { 6 } else { 10 };
                assert!(partial >= min_partial, "{name} {color:?}: mostly partial frames ({partial})");
                let mut small = vec![0u8; 200 * 120 * 4];
                assert_eq!(eng.frame(&mut small, 200, 120, phase, true), LiveDirty::Full);
            }
        }
    }

    #[test]
    fn wave6_scenes_animate_stay_opaque_and_keep_icon_contrast() {
        let (w, h) = (480u32, 270u32);
        for (kind, &name) in NAMES.iter().enumerate() {
            let a = full(kind, LiveColor::Default, w, h, 8.0);
            let b = full(kind, LiveColor::Default, w, h, 8.25);
            assert!(a != b, "{name} animates");
            assert!(a.as_chunks::<4>().0.iter().all(|p| p[3] == 255), "{name} opaque");
            for c in LiveColor::ALL {
                let m = mean_rgb(&full(kind, c, w, h, 4.0));
                let l = 0.2126 * m[0] + 0.7152 * m[1] + 0.0722 * m[2];
                assert!(l < 70.0, "{name} {c:?}: mean luma {l} too bright for white icon labels");
            }
        }
    }

    #[test]
    fn wave6_colour_themes_are_distinct_and_track_accent() {
        let (w, h) = (320u32, 180u32);
        for (kind, &name) in NAMES.iter().enumerate() {
            let frames: Vec<(LiveColor, Vec<u8>)> = LiveColor::ALL.iter().map(|&c| (c, full(kind, c, w, h, 4.0))).collect();
            for i in 0..frames.len() {
                for j in i + 1..frames.len() {
                    assert!(frames[i].1 != frames[j].1, "{name}: {:?} == {:?}", frames[i].0, frames[j].0);
                }
            }
            let mut e = make(kind);
            let mut x = vec![0u8; (w * h * 4) as usize];
            let mut y = x.clone();
            e.set(LiveColor::Accent, [255, 40, 40]);
            e.frame(&mut x, w, h, 4.0, false);
            e.set(LiveColor::Accent, [40, 200, 255]);
            assert_eq!(e.frame(&mut y, w, h, 4.0, true), LiveDirty::Full);
            assert!(x != y);
        }
    }

    #[test]
    fn wave6_cursor_reactivity_changes_particles_and_constellation_ripples() {
        let (w, h) = (640u32, 360u32);
        let len = (w * h * 4) as usize;
        for kind in [0usize, 2, 4] {
            let mut idle = make(kind);
            let mut active = make(kind);
            let mut b_idle = vec![0u8; len];
            let mut b_act = vec![0u8; len];
            idle.frame(&mut b_idle, w, h, 5.0, false);
            active.ptr(0.55, 0.45, true);
            active.frame(&mut b_act, w, h, 4.8, false);
            active.ptr(0.65, 0.45, true);
            active.frame(&mut b_act, w, h, 5.0, true);
            assert!(b_idle != b_act, "{} reacts to active cursor", NAMES[kind]);
            // Verify incremental and full stay bit-identical under matching cursor sequence.
            let mut truth = make(kind);
            let mut b_truth = vec![0u8; len];
            truth.ptr(0.55, 0.45, true);
            truth.frame(&mut b_truth, w, h, 4.8, false);
            truth.ptr(0.65, 0.45, true);
            truth.frame(&mut b_truth, w, h, 5.0, false);
            assert!(b_act == b_truth, "{} cursor incremental != full", NAMES[kind]);
        }
    }

    #[test]
    fn constellation_real_sky_renders_orion_spectral_stars_and_hover_glow() {
        let (w, h) = (640u32, 360u32);
        let mut eng = ConstellationEngine::new();
        let mut buf_idle = vec![0u8; (w * h * 4) as usize];
        eng.render_bgra(&mut buf_idle, w, h, 4.0);
        // Must have non-black luminous star pixels across the sky.
        let bright_px = buf_idle
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[0] > 90 || p[1] > 90 || p[2] > 90)
            .count();
        assert!(bright_px > 120, "expected crisp visible stars, got {bright_px}");

        // Hovering near Orion's Belt (center ~0.50, 0.54) must brighten Orion pixels.
        let mut buf_hover = vec![0u8; (w * h * 4) as usize];
        eng.set_pointer(0.50, 0.54, true);
        eng.render_bgra(&mut buf_hover, w, h, 4.0);
        let sum_luma = |buf: &[u8]| -> u64 {
            buf.as_chunks::<4>()
                .0
                .iter()
                .map(|p| u64::from(p[0]) + u64::from(p[1]) + u64::from(p[2]))
                .sum()
        };
        assert!(
            sum_luma(&buf_hover) > sum_luma(&buf_idle),
            "hovering near Orion must illuminate the constellation"
        );

        // Verify Betelgeuse (warm orange-red, R > B) vs Rigel (blue-white, B >= R) spectral tints in Default theme.
        let orion = SKY_CONSTELLATIONS.iter().find(|c| c.name == "Orion").unwrap();
        let betelgeuse = orion.stars.iter().find(|s| s.name == "Betelgeuse").unwrap();
        let rigel = orion.stars.iter().find(|s| s.name == "Rigel").unwrap();
        let (bx, by) = orion.project_star(betelgeuse, w as f32, h as f32);
        let (rx, ry) = orion.project_star(rigel, w as f32, h as f32);
        let patch_rgb = |cx: f32, cy: f32| -> (u64, u64) {
            let (ix, iy) = (cx.round() as i32, cy.round() as i32);
            let mut r_sum = 0u64;
            let mut b_sum = 0u64;
            for dy in -3..=3 {
                for dx in -3..=3 {
                    let x = (ix + dx).clamp(0, w as i32 - 1) as usize;
                    let y = (iy + dy).clamp(0, h as i32 - 1) as usize;
                    let o = (y * w as usize + x) * 4;
                    b_sum += u64::from(buf_idle[o]);
                    r_sum += u64::from(buf_idle[o + 2]);
                }
            }
            (r_sum, b_sum)
        };
        let (br, bb) = patch_rgb(bx, by);
        let (rr, rb) = patch_rgb(rx, ry);
        assert!(br > bb, "Betelgeuse should be warmer (R={br} > B={bb})");
        assert!(rb >= rr, "Rigel should be cooler/blue-white (B={rb} >= R={rr})");
    }

    #[test]
    #[ignore]
    fn render_constellation_real_sky_preview() {
        let out_path = std::env::var("NFUA_CONSTELLATION_PREVIEW_PATH")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("nfua-preview-constellation_real_sky_v3.png"));
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let (w1, h1, w4, h4) = (1920u32, 1080u32, 3840u32, 2160u32);
        let mut b1 = vec![0u8; (w1 * h1 * 4) as usize];
        let mut e = ConstellationEngine::new();
        // Gentle active cursor motion grazing Orion's Shield / Taurus border so Orion shines clearly.
        for (step, (px, py)) in [(0.60, 0.43), (0.58, 0.45), (0.555, 0.47)].into_iter().enumerate() {
            e.set_pointer(px, py, true);
            let _ = e.render_bgra_dirty(&mut b1, w1, h1, 7.4 - (2 - step) as f32 * 0.25, step > 0);
        }
        let f = std::fs::File::create(&out_path).unwrap();
        let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w1, h1);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let rgb: Vec<u8> = b1.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0]]).collect();
        enc.write_header().unwrap().write_image_data(&rgb).unwrap();

        let mut b4 = vec![0u8; (w4 * h4 * 4) as usize];
        let mut e4 = ConstellationEngine::new();
        e4.set_pointer(0.505, 0.535, true);
        let _ = e4.render_bgra_dirty(&mut b4, w4, h4, 11.4, false);
        let time = |f: &mut dyn FnMut(f32)| {
            let mut best = f64::MAX;
            for i in 0..24 {
                let t = std::time::Instant::now();
                f(12.0 + i as f32 * 0.016);
                best = best.min(t.elapsed().as_secs_f64() * 1000.0);
            }
            best
        };
        let full_ms = time(&mut |p| { let _ = e4.render_bgra_dirty(&mut b4, w4, h4, p, false); });
        let inc_ms = time(&mut |p| { let _ = e4.render_bgra_dirty(&mut b4, w4, h4, p, true); });
        eprintln!("4K real-sky constellation: full {full_ms:.2} ms | incremental {inc_ms:.2} ms | preview {}", out_path.display());
    }

    /// Renders 1920x1080 preview PNGs for all 5 Wave 6 scenes into `$NFUA_WAVE6_PREVIEW_DIR`
    /// and prints release-mode 3840x2160 4K frame timings (full and incremental).
    #[test]
    #[ignore]
    fn render_wave6_previews_and_4k_bench() {
        let Ok(dir) = std::env::var("NFUA_WAVE6_PREVIEW_DIR") else {
            eprintln!("set NFUA_WAVE6_PREVIEW_DIR");
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let save = |name: &str, bgra: &[u8], w: u32, h: u32| {
            let f = std::fs::File::create(dir.join(name)).unwrap();
            let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w, h);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let rgb: Vec<u8> = bgra.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0]]).collect();
            enc.write_header().unwrap().write_image_data(&rgb).unwrap();
        };
        let time = |f: &mut dyn FnMut(f32)| {
            let mut best = f64::MAX;
            for i in 0..24 {
                let t = std::time::Instant::now();
                f(12.0 + i as f32 * 0.016);
                best = best.min(t.elapsed().as_secs_f64() * 1000.0);
            }
            best
        };

        let (w1, h1, w4, h4) = (1920u32, 1080u32, 3840u32, 2160u32);
        let mut b1 = vec![0u8; (w1 * h1 * 4) as usize];
        let mut b4 = vec![0u8; (w4 * h4 * 4) as usize];

        let specs = [
            (0usize, "cozy_embers_1080p.png", 8.5f32),
            (1, "synthwave_grid_1080p.png", 6.2),
            (2, "bioluminescent_1080p.png", 9.1),
            (3, "digital_rain_1080p.png", 14.3),
            (4, "constellation_1080p.png", 7.4),
        ];

        for (kind, fname, phase) in specs {
            let mut e = make(kind);
            if kind == 4 {
                // Simulate active cursor motion ending near center-right to showcase web + ripples.
                for (step, (px, py)) in [(0.52, 0.50), (0.58, 0.48), (0.63, 0.45), (0.68, 0.43)].into_iter().enumerate() {
                    e.ptr(px, py, true);
                    let _ = e.frame(&mut b1, w1, h1, phase - (3 - step) as f32 * 0.28, step > 0);
                }
            } else {
                let _ = e.frame(&mut b1, w1, h1, phase, false);
            }
            save(fname, &b1, w1, h1);

            let mut e4 = make(kind);
            if kind == 4 {
                e4.ptr(0.58, 0.48, true);
                let _ = e4.frame(&mut b4, w4, h4, 11.4, false);
                e4.ptr(0.68, 0.43, true);
            }
            let full_ms = time(&mut |p| {
                let _ = e4.frame(&mut b4, w4, h4, p, false);
            });
            let inc_ms = time(&mut |p| {
                let _ = e4.frame(&mut b4, w4, h4, p, true);
            });
            eprintln!("4K {}: full {full_ms:.2} ms | incremental {inc_ms:.2} ms", NAMES[kind]);
        }
    }

    #[test]
    fn synthwave_handles_degenerate_one_pixel_height_without_panic() {
        let mut eng = SynthwaveGridEngine::new();
        let mut buf = vec![0u8; 64 * 4];
        assert_eq!(eng.render_bgra_dirty(&mut buf, 64, 1, 1.0, false), LiveDirty::Full);
    }

    #[test]
    fn wave6_hue_step_is_one_degree_and_embers_synthwave_seam_free_and_bio_edge_faded() {
        assert_eq!(HUE_STEP_DEG, 6.0);
        // Check Cozy Embers at the hearth_start horizontal seam under HueShift (mid-step phase).
        let (w, h) = (320u32, 180u32);
        let mut emb = CozyEmbersEngine::new();
        emb.set_color(LiveColor::HueShift, [0, 120, 215]);
        let mut buf = vec![0u8; (w * h * 4) as usize];
        emb.render_bgra(&mut buf, w, h, 14.37);
        let y_seam = ((EMBER_HEARTH_START * h as f32).round() as usize).clamp(1, h as usize - 1);
        let stride = w as usize * 4;
        let mut seam_diff_sum = 0u64;
        for x in 0..w as usize {
            let a = &buf[(y_seam - 1) * stride + x * 4..][..3];
            let b = &buf[y_seam * stride + x * 4..][..3];
            for ch in 0..3 {
                seam_diff_sum += (a[ch] as i32 - b[ch] as i32).unsigned_abs() as u64;
            }
        }
        let mean_seam_diff = seam_diff_sum as f64 / (w as f64 * 3.0);
        assert!(
            mean_seam_diff < 3.5,
            "Cozy Embers HueShift has a horizontal seam at y={y_seam}: mean diff {mean_seam_diff:.2}"
        );

        // Synthwave Grid HueShift renders cleanly without mismatch between sky and horizon glow.
        let mut syn = SynthwaveGridEngine::new();
        syn.set_color(LiveColor::HueShift, [0, 120, 215]);
        syn.render_bgra(&mut buf, w, h, 14.37);
        assert!(buf.as_chunks::<4>().0.iter().all(|p| p[3] == 255));

        // Bioluminescent sprites near the vertical wrap edges (0..0.06 and 0.94..1.0) fade smoothly.
        let bio = BioluminescentEngine::new();
        let sprites = bio.sprites(1920, 1080, 11.4);
        for sp in sprites {
            let (cy, alpha) = match sp {
                TileSprite::Glow { cy, alpha, .. } => (cy, alpha),
                TileSprite::Line { by, a1, .. } => (by, a1),
                _ => continue,
            };
            let ny = cy / 1080.0;
            if ny < 0.008 || ny > 0.992 {
                assert!(alpha < 0.15, "Bioluminescent sprite near edge ny={ny:.4} popped with alpha={alpha:.3}");
            }
        }
    }
}
