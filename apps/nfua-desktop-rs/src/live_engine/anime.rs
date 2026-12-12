//! Anime-inspired procedural live scenes: `midnight-rain`, `sakura-night`, `twilight-comets`.
//!
//! Every scene is split the same way:
//! - a rich **static backdrop** (sky gradient, bokeh / moon / stars / Milky Way veil), built once
//!   per `(w, h, live_color, accent)` on the worker pool with a 4×4 ordered dither so the wide,
//!   dark gradients never band on 4K panels;
//! - a handful of **moving sprites** (rain streaks, ripples, petals, comets, twinkles), each a pure
//!   function of the scene clock, drawn into small disjoint boxes.
//!
//! Incremental frames restore only the previous and current sprite boxes from the cached backdrop
//! (merged into non-overlapping rectangles) and redraw the sprites there, returning
//! `LiveDirty::Rects`; the shell then uploads them in ≤ 16 strips (`coalesce_present_strips`).
//! Because the sprites are drawn in the same order into the same boxes on a full frame, an
//! incremental frame is bit-identical to a full one: no ghost trails.

use super::palette::{self, Rgb};
use super::{live_pool, lock, split_rows, DirtyRect, LiveColor, LiveDirty};
use std::f32::consts::{PI, TAU};
use std::sync::OnceLock;

// ---------------------------------------------------------------------------
// Small maths helpers
// ---------------------------------------------------------------------------

fn hash32(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^ (x >> 16)
}

/// Deterministic `[0, 1)` value for item `i` and stream `salt`.
fn rnd(i: u32, salt: u32) -> f32 {
    (hash32(i.wrapping_mul(0x9e37_79b9) ^ hash32(salt.wrapping_add(0x632b_e5ab))) >> 8) as f32 / (1u32 << 24) as f32
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    palette::mix(a, b, t)
}

fn hex(c: u32) -> Rgb {
    [((c >> 16) & 255) as f32, ((c >> 8) & 255) as f32, (c & 255) as f32]
}

fn luma(c: Rgb) -> f32 {
    0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
}

/// `c` rescaled to luminance `l` (black stays black).
fn with_luma(c: Rgb, l: f32) -> Rgb {
    let cl = luma(c);
    if cl < 1.0 {
        c
    } else {
        palette::scale(c, l / cl).map(|v| v.clamp(0.0, 255.0))
    }
}

/// Fast `exp(-x)` for `x >= 0`: degree-4 minimax approximation of `2^(-x / ln 2)` (~1.5e-5 max
/// error, zero `OnceLock` / LUT memory traffic, fully SIMD-friendly).
// The polynomial coefficients are a minimax fit; the first one only resembles ln 2.
#[allow(clippy::approx_constant)]
#[inline(always)]
fn exp_neg(x: f32) -> f32 {
    if x >= 12.0 {
        return 0.0;
    }
    let z = x.max(0.0) * std::f32::consts::LOG2_E;
    let n = z as i32;
    let f = z - n as f32;
    // Exact at f = 0 (1.0) and f = 1 (0.5); max relative error < 2e-5 across [0, 1].
    let p = 1.0 + f * (-0.693_147_2 + f * (0.240_226_5 + f * (-0.055_504_1 + f * 0.008_424_8)));
    f32::from_bits(((127 - n) as u32) << 23) * p
}

/// Sky gradient through `stops` (`(position, colour)`, ascending), smooth between stops.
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

/// Screen blend of `c` (8-bit levels) onto `d`.
#[inline(always)]
fn screen(d: Rgb, c: Rgb) -> Rgb {
    [
        d[0] + (255.0 - d[0]) * (c[0] / 255.0).min(1.0),
        d[1] + (255.0 - d[1]) * (c[1] / 255.0).min(1.0),
        d[2] + (255.0 - d[2]) * (c[2] / 255.0).min(1.0),
    ]
}

/// 4×4 ordered Bayer dither offsets in `[-15, +15]` thirty-seconds of an LSB (`[-0.5, +0.5)`, zero DC bias).
const BAYER4: [[i32; 4]; 4] = [
    [-15, 1, -11, 5],
    [9, -7, 13, -3],
    [-9, 7, -13, 3],
    [15, -1, 11, -5],
];

/// Pre-scaled negated Bayer dither + 0.5 rounding bias for sprite stores: `0.5 - dither(x, y)`.
const SPRITE_DITHER_BIAS: [[f32; 4]; 4] = [
    [0.5 + 15.0 / 32.0, 0.5 - 1.0 / 32.0, 0.5 + 11.0 / 32.0, 0.5 - 5.0 / 32.0],
    [0.5 - 9.0 / 32.0, 0.5 + 7.0 / 32.0, 0.5 - 13.0 / 32.0, 0.5 + 3.0 / 32.0],
    [0.5 + 9.0 / 32.0, 0.5 - 7.0 / 32.0, 0.5 + 13.0 / 32.0, 0.5 - 3.0 / 32.0],
    [0.5 - 15.0 / 32.0, 0.5 + 1.0 / 32.0, 0.5 - 11.0 / 32.0, 0.5 + 5.0 / 32.0],
];

#[inline(always)]
fn dither(x: usize, y: usize) -> f32 {
    BAYER4[y & 3][x & 3] as f32 * (1.0 / 32.0)
}

#[inline(always)]
fn quantize_dither(v: f32, d: f32) -> u8 {
    (v + d + 0.5).clamp(0.0, 255.0) as u8
}

/// Pre-scaled negated Bayer dither + 0.5 rounding bias in Q8 (`128 - BAYER4 * 8` in `[8, 248]`).
const SPRITE_DITHER_Q8: [[i32; 4]; 4] = [
    [128 + 15 * 8, 128 - 8, 128 + 11 * 8, 128 - 5 * 8],
    [128 - 9 * 8, 128 + 7 * 8, 128 - 13 * 8, 128 + 3 * 8],
    [128 + 9 * 8, 128 - 7 * 8, 128 + 13 * 8, 128 - 3 * 8],
    [128 - 15 * 8, 128 + 8, 128 - 11 * 8, 128 + 5 * 8],
];

/// Fast integer Q8 screen blend of `(cr, cg, cb)` in `0..=256` onto BGRA pixel `p` (zero `u8<->f32`).
#[inline(always)]
fn screen_store_q8(p: &mut [u8], cr: i32, cg: i32, cb: i32, bias_q8: i32) {
    let dr = i32::from(p[2]);
    let dg = i32::from(p[1]);
    let db = i32::from(p[0]);
    p[2] = (dr + (((255 - dr) * cr + bias_q8) >> 8)).min(255) as u8;
    p[1] = (dg + (((255 - dg) * cg + bias_q8) >> 8)).min(255) as u8;
    p[0] = (db + (((255 - db) * cb + bias_q8) >> 8)).min(255) as u8;
}

/// Fast screen blend of `c_norm = (c * a / 255).min(1.0)` onto BGRA pixel `p` with pre-fetched Q8 bias.
#[inline(always)]
fn screen_store_norm_q8(p: &mut [u8], c_norm: Rgb, bias_q8: i32) {
    let cr = (c_norm[0].min(1.0) * 256.0 + 0.5) as i32;
    let cg = (c_norm[1].min(1.0) * 256.0 + 0.5) as i32;
    let cb = (c_norm[2].min(1.0) * 256.0 + 0.5) as i32;
    screen_store_q8(p, cr, cg, cb, bias_q8);
}

/// Smooth 2-D value noise in `[0, 1]` (cell size 1).
fn value_noise(x: f32, y: f32, salt: u32) -> f32 {
    let (xi, yi) = (x.floor(), y.floor());
    let (fx, fy) = (x - xi, y - yi);
    let (sx, sy) = (fx * fx * (3.0 - 2.0 * fx), fy * fy * (3.0 - 2.0 * fy));
    let h = |dx: i32, dy: i32| {
        let k = (xi as i32 + dx) as u32 ^ ((yi as i32 + dy) as u32).wrapping_mul(0x27d4_eb2d);
        rnd(k, salt)
    };
    let top = h(0, 0) + (h(1, 0) - h(0, 0)) * sx;
    let bot = h(0, 1) + (h(1, 1) - h(0, 1)) * sx;
    top + (bot - top) * sy
}

/// Hue rotation for the `hue_shift` theme at `deg` (identity elsewhere).
fn hue_rot(c: Rgb, m: &Option<[[f32; 3]; 3]>) -> Rgb {
    match m {
        Some(m) => palette::apply(m, c),
        None => c,
    }
}

/// Backdrop hue step of the `hue_shift` theme: 6° steps (~3 s apart at 1x) keep 4K FPS rock-solid
/// while sprites rotate continuously every frame and dark skies shift by <= 1-2 RGB units per step.
const HUE_STEP_DEG: f32 = 6.0;

fn hue_step(color: LiveColor, phase: f32) -> i32 {
    if color == LiveColor::HueShift {
        (palette::hue_shift_deg(phase) / HUE_STEP_DEG) as i32
    } else {
        0
    }
}

/// Continuous hue matrix of the `hue_shift` theme for the sprites.
fn sprite_hue(color: LiveColor, phase: f32) -> Option<[[f32; 3]; 3]> {
    (color == LiveColor::HueShift).then(|| palette::hue_matrix(-palette::hue_shift_deg(phase)))
}

/// Hue matrix of a cached backdrop step.
fn step_hue(color: LiveColor, step: i32) -> Option<[[f32; 3]; 3]> {
    (color == LiveColor::HueShift).then(|| palette::hue_matrix(-(step as f32) * HUE_STEP_DEG))
}

/// Theme tones (`None` for `Default` and `HueShift`, which turn the signature colours instead).
fn theme_tones(color: LiveColor, accent: [u8; 3]) -> Option<palette::Tones> {
    match color {
        LiveColor::Default | LiveColor::HueShift => None,
        c => palette::tones(c, accent, 0.0),
    }
}

// ---------------------------------------------------------------------------
// Sprites
// ---------------------------------------------------------------------------

const LINE_RAMP_STEPS: usize = 64;

/// Cached unit ramps `t^gamma` for the fixed sprite gammas (eliminates per-frame `powf` calls
/// and `Box<Line>` heap allocations).
fn unit_ramp(gamma: f32) -> &'static [f32; LINE_RAMP_STEPS + 1] {
    const GAMMAS: [f32; 6] = [1.2, 1.3, 1.4, 1.5, 1.6, 1.7];
    static RAMPS: OnceLock<[[f32; LINE_RAMP_STEPS + 1]; 6]> = OnceLock::new();
    let ramps = RAMPS.get_or_init(|| {
        let mut out = [[0.0f32; LINE_RAMP_STEPS + 1]; 6];
        for (gi, &g) in GAMMAS.iter().enumerate() {
            for (i, v) in out[gi].iter_mut().enumerate() {
                *v = (i as f32 / LINE_RAMP_STEPS as f32).powf(g);
            }
        }
        out
    });
    let idx = (((gamma - 1.2) * 10.0).round() as usize).min(5);
    &ramps[idx]
}

/// A tapered streak from `a` (t = 0) to `b` (t = 1): half-width, colour and opacity interpolate
/// along it (opacity as `t^gamma`). `soft` = Gaussian cross-section (plasma tails), otherwise a
/// crisp anti-aliased edge (rain).
#[derive(Clone, Copy, Debug)]
struct Line {
    a: [f32; 2],
    b: [f32; 2],
    hw0: f32,
    hw1: f32,
    /// Pre-normalised (`c / 255`) start colour and delta (`(c1 - c0) / 255`).
    c0_n: Rgb,
    dc_n: Rgb,
    a0: f32,
    da: f32,
    ramp: &'static [f32; LINE_RAMP_STEPS + 1],
    soft: bool,
}

impl Line {
    #[allow(clippy::too_many_arguments)]
    fn new(
        a: [f32; 2],
        b: [f32; 2],
        hw0: f32,
        hw1: f32,
        c0: Rgb,
        c1: Rgb,
        a0: f32,
        a1: f32,
        gamma: f32,
        soft: bool,
    ) -> Self {
        const INV255: f32 = 1.0 / 255.0;
        let c0_n = [c0[0] * INV255, c0[1] * INV255, c0[2] * INV255];
        let dc_n = [(c1[0] - c0[0]) * INV255, (c1[1] - c0[1]) * INV255, (c1[2] - c0[2]) * INV255];
        Self { a, b, hw0, hw1, c0_n, dc_n, a0, da: a1 - a0, ramp: unit_ramp(gamma), soft }
    }
}

/// Radial glow (`exp(-d²)`, cut at 3 radii) with an optional 4-point cross flare.
#[derive(Clone, Copy, Debug)]
struct Glow {
    c: [f32; 2],
    r: f32,
    color: Rgb,
    alpha: f32,
    /// Flare arm length (px), 0 = none.
    flare: f32,
    /// Flare arm half-width at the centre (px; the arms taper to ~half towards their tips),
    /// 0 = derived from `r`.
    spike: f32,
}

/// Thin anti-aliased ellipse outline (water ripple).
#[derive(Clone, Copy, Debug)]
struct Ring {
    c: [f32; 2],
    rx: f32,
    ry: f32,
    hw: f32,
    color: Rgb,
    alpha: f32,
}

/// A notched sakura petal tumbling in 3-D: `roll` turns it in the screen plane, `fu` / `fv`
/// (cos yaw / cos pitch, signed) foreshorten its length / width as it flips.
#[derive(Clone, Copy, Debug)]
struct Petal {
    c: [f32; 2],
    len: f32,
    roll: (f32, f32),
    fu: f32,
    fv: f32,
    base: Rgb,
    light: Rgb,
    pearl: Rgb,
    vein: Rgb,
    vein_k: f32,
    alpha: f32,
}

#[derive(Clone, Copy, Debug)]
enum Sprite {
    Line(Line),
    Glow(Glow),
    Ring(Ring),
    Petal(Petal),
}

impl Sprite {
    #[allow(clippy::too_many_arguments)]
    fn line(
        a: [f32; 2],
        b: [f32; 2],
        hw0: f32,
        hw1: f32,
        c0: Rgb,
        c1: Rgb,
        a0: f32,
        a1: f32,
        gamma: f32,
        soft: bool,
    ) -> Self {
        Self::Line(Line::new(a, b, hw0, hw1, c0, c1, a0, a1, gamma, soft))
    }
}

fn clip_rect(x0: f32, y0: f32, x1: f32, y1: f32, w: u32, h: u32) -> Option<DirtyRect> {
    let r = DirtyRect {
        x0: (x0.floor() as i32).clamp(0, w as i32),
        y0: (y0.floor() as i32).clamp(0, h as i32),
        x1: (x1.ceil() as i32 + 1).clamp(0, w as i32),
        y1: (y1.ceil() as i32 + 1).clamp(0, h as i32),
    };
    (!r.is_empty()).then_some(r)
}

#[cfg(test)]
#[inline(always)]
fn store(p: &mut [u8], c: Rgb, x: i32, y: i32) {
    // Negated backdrop Bayer phase cancels correlated quantization error when blending soft
    // comet wakes / glows over the pre-dithered backdrop while preserving untouched pixels.
    let d = -dither(x as usize, y as usize);
    p[2] = quantize_dither(c[0], d);
    p[1] = quantize_dither(c[1], d);
    p[0] = quantize_dither(c[2], d);
}

impl Line {
    /// Coarse evaluation grid stride for wide smooth Gaussian wakes (global grid-aligned so
    /// incremental frames remain bit-identical to full frames, PSNR > 60 dB vs native 4K).
    #[inline(always)]
    fn coarse_step(&self) -> i32 {
        if !self.soft {
            return 1;
        }
        let min_hw = self.hw0.min(self.hw1);
        if min_hw >= 12.0 {
            4
        } else if min_hw >= 3.0 {
            2
        } else {
            1
        }
    }

    #[inline(always)]
    fn ramp_at(&self, t: f32) -> f32 {
        let f = t * LINE_RAMP_STEPS as f32;
        let i = (f as usize).min(LINE_RAMP_STEPS - 1);
        self.a0 + self.da * (self.ramp[i] + (self.ramp[i + 1] - self.ramp[i]) * (f - i as f32))
    }

    /// Tight perpendicular reach (px) at parameter `t ∈ [0, 1]`.
    #[inline]
    fn reach_at(&self, t: f32) -> f32 {
        let ra = self.ramp_at(t);
        if ra <= 0.002 {
            return 0.0;
        }
        let hw = self.hw0 + (self.hw1 - self.hw0) * t;
        if self.soft {
            let k = (ra * 500.0).ln().max(0.0).sqrt().min(2.6);
            let pad = self.coarse_step() as f32 + 0.5;
            hw * k + pad
        } else {
            hw + 1.5
        }
    }

    /// Maximum perpendicular reach (px) across the streak.
    fn max_reach(&self) -> f32 {
        if !self.soft {
            return self.hw0.max(self.hw1) + 1.5;
        }
        let mut best = 0.0f32;
        for k in 0..=16 {
            best = best.max(self.reach_at(k as f32 * (1.0 / 16.0)));
        }
        best
    }

    /// Disjoint boxes covering the streak: pieces of ≤ 40 px along its major axis, each using
    /// the local tapered reach instead of the global maximum width.
    fn boxes(&self, w: u32, h: u32, out: &mut Vec<DirtyRect>) {
        let max_pad = self.max_reach();
        if max_pad <= 0.0 {
            return;
        }
        let (dx, dy) = (self.b[0] - self.a[0], self.b[1] - self.a[1]);
        let len = (dx * dx + dy * dy).sqrt().max(1e-3);
        let major_x = dx.abs() >= dy.abs();
        let (am, bm, an, bn) = if major_x { (self.a[0], self.b[0], self.a[1], self.b[1]) } else { (self.a[1], self.b[1], self.a[0], self.b[0]) };
        let c_pad = if self.coarse_step() > 1 { self.coarse_step() as f32 + 0.5 } else { 0.0 };
        let r_a = self.reach_at(0.0).max(c_pad);
        let r_b = self.reach_at(1.0).max(c_pad);
        let (m0, m1) = if am <= bm { (am - r_a.max(max_pad * 0.25), bm + r_b) } else { (bm - r_b, am + r_a.max(max_pad * 0.25)) };
        let span = bm - am;
        let dt_margin = (max_pad / len).min(0.5);
        let t_of_m = |m: f32| if span.abs() < 1e-3 { 0.5 } else { ((m - am) / span).clamp(0.0, 1.0) };
        let minor_at = |m: f32| an + (bn - an) * t_of_m(m);
        let pieces = (((m1 - m0) / 40.0).ceil() as usize).max(1);
        let step = (m1 - m0) / pieces as f32;
        let mut last_end: Option<i32> = None;
        for k in 0..pieces {
            let p0 = m0 + step * k as f32;
            let p1 = p0 + step;
            let (ta, tb) = (t_of_m(p0), t_of_m(p1));
            let t_lo = (ta.min(tb) - dt_margin).clamp(0.0, 1.0);
            let t_hi = (ta.max(tb) + dt_margin).clamp(0.0, 1.0);
            let pad = self
                .reach_at(t_lo)
                .max(self.reach_at(0.5 * (t_lo + t_hi)))
                .max(self.reach_at(t_hi))
                .min(max_pad);
            if pad <= 0.0 {
                continue;
            }
            let pad_m = pad + 1.0;
            let (na, nb) = (minor_at(p0 - pad_m), minor_at(p1 + pad_m));
            let (n0, n1) = (na.min(nb) - pad_m, na.max(nb) + pad_m);
            // Integer piece bounds along the major axis must not overlap.
            let mut i0 = p0.floor() as i32;
            if let Some(e) = last_end {
                i0 = i0.max(e);
            }
            let i1 = (p1.floor() as i32 + 1).max(i0);
            last_end = Some(i1);
            let (x0, y0, x1, y1) = if major_x { (i0 as f32, n0, i1 as f32 - 1.0, n1) } else { (n0, i0 as f32, n1, i1 as f32 - 1.0) };
            if let Some(r) = clip_rect(x0, y0, x1, y1, w, h) {
                out.push(r);
            }
        }
    }

    #[inline(always)]
    fn eval_soft_norm(&self, px: f32, py: f32, dx: f32, dy: f32, t_raw: f32, reach2: f32) -> Rgb {
        let t = t_raw.clamp(0.0, 1.0);
        let ex = px - dx * t;
        let ey = py - dy * t;
        let d2 = ex * ex + ey * ey;
        if d2 >= reach2 {
            return [0.0; 3];
        }
        let ra = self.ramp_at(t);
        if ra <= 0.002 {
            return [0.0; 3];
        }
        let hw = (self.hw0 + (self.hw1 - self.hw0) * t).max(0.3);
        let ih = 1.0 / hw;
        let a = ra * exp_neg(d2 * ih * ih);
        if a <= 0.002 {
            return [0.0; 3];
        }
        [
            (self.c0_n[0] + self.dc_n[0] * t) * a,
            (self.c0_n[1] + self.dc_n[1] * t) * a,
            (self.c0_n[2] + self.dc_n[2] * t) * a,
        ]
    }

    fn draw_coarse_soft(&self, chunk: &mut [u8], stride: usize, y_base: i32, r: DirtyRect, step: i32) {
        let (dx, dy) = (self.b[0] - self.a[0], self.b[1] - self.a[1]);
        let inv_len2 = 1.0 / (dx * dx + dy * dy).max(1e-6);
        let reach = self.max_reach();
        let reach2 = reach * reach;
        let mask = !(step - 1);
        let ex0 = r.x0 & mask;
        let ex1 = (r.x1 + step - 1) & mask;
        let nx = ((ex1 - ex0) / step) as usize;
        if nx == 0 {
            return;
        }
        let ey0 = r.y0 & mask;
        let ey1 = (r.y1 + step - 1) & mask;
        let step_f = step as f32;
        let inv_step = 1.0 / step_f;
        let dt_dx = dx * inv_len2 * step_f;

        const STACK_N: usize = 128;
        let mut top_s = [[0.0f32; 3]; STACK_N];
        let mut bot_s = [[0.0f32; 3]; STACK_N];
        let mut top_h = Vec::new();
        let mut bot_h = Vec::new();
        let (mut top, mut bot): (&mut [Rgb], &mut [Rgb]) = if nx < STACK_N {
            (&mut top_s[..=nx], &mut bot_s[..=nx])
        } else {
            top_h.resize(nx + 1, [0.0; 3]);
            bot_h.resize(nx + 1, [0.0; 3]);
            (&mut top_h, &mut bot_h)
        };

        let eval_row = |gy: i32, out: &mut [Rgb]| -> bool {
            let py = gy as f32 + 0.5 - self.a[1];
            let mut px = ex0 as f32 + 0.5 - self.a[0];
            let mut t_raw = (px * dx + py * dy) * inv_len2;
            let mut any = false;
            for slot in out.iter_mut() {
                let v = self.eval_soft_norm(px, py, dx, dy, t_raw, reach2);
                if v[0] + v[1] + v[2] > 0.0 {
                    any = true;
                }
                *slot = v;
                px += step_f;
                t_raw += dt_dx;
            }
            any
        };
        let mut top_any = eval_row(ey0, top);
        let shift = if step == 4 { 2 } else { 1 };

        let mut ey = ey0;
        while ey < ey1 {
            let bot_any = eval_row(ey + step, bot);
            if top_any || bot_any {
                let gy_lo = ey.max(r.y0);
                let gy_hi = (ey + step).min(r.y1);
                for gy in gy_lo..gy_hi {
                    let wy = (gy - ey) as f32 * inv_step;
                    let wy0 = 1.0 - wy;
                    let row = &mut chunk[(gy - y_base) as usize * stride..][..stride];
                    let bayer = &SPRITE_DITHER_Q8[(gy as usize) & 3];
                    for k in 0..nx {
                        let t0 = top[k];
                        let t1 = top[k + 1];
                        let b0 = bot[k];
                        let b1 = bot[k + 1];
                        if t0[0] + t0[1] + t0[2] + t1[0] + t1[1] + t1[2] + b0[0] + b0[1] + b0[2] + b1[0] + b1[1] + b1[2] == 0.0 {
                            continue;
                        }
                        let r0 = ((t0[0] * wy0 + b0[0] * wy).min(1.0) * 65536.0) as i32;
                        let g0 = ((t0[1] * wy0 + b0[1] * wy).min(1.0) * 65536.0) as i32;
                        let bl0 = ((t0[2] * wy0 + b0[2] * wy).min(1.0) * 65536.0) as i32;
                        let r1 = ((t1[0] * wy0 + b1[0] * wy).min(1.0) * 65536.0) as i32;
                        let g1 = ((t1[1] * wy0 + b1[1] * wy).min(1.0) * 65536.0) as i32;
                        let bl1 = ((t1[2] * wy0 + b1[2] * wy).min(1.0) * 65536.0) as i32;
                        let dr = (r1 - r0) >> shift;
                        let dg = (g1 - g0) >> shift;
                        let dbl = (bl1 - bl0) >> shift;
                        let gx_base = ex0 + (k as i32) * step;
                        let gx_lo = gx_base.max(r.x0);
                        let gx_hi = (gx_base + step).min(r.x1);
                        let off_s = gx_lo - gx_base;
                        let mut cr = r0 + dr * off_s;
                        let mut cg = g0 + dg * off_s;
                        let mut cb = bl0 + dbl * off_s;
                        for gx in gx_lo..gx_hi {
                            let (qr, qg, qb) = ((cr + 128) >> 8, (cg + 128) >> 8, (cb + 128) >> 8);
                            if (qr | qg | qb) > 0 {
                                let o = gx as usize * 4;
                                screen_store_q8(&mut row[o..o + 3], qr, qg, qb, bayer[(gx as usize) & 3]);
                            }
                            cr += dr;
                            cg += dg;
                            cb += dbl;
                        }
                    }
                }
            }
            std::mem::swap(&mut top, &mut bot);
            top_any = bot_any;
            ey += step;
        }
    }

    fn draw(&self, chunk: &mut [u8], stride: usize, y_base: i32, r: DirtyRect) {
        let step = self.coarse_step();
        if step > 1 {
            self.draw_coarse_soft(chunk, stride, y_base, r, step);
            return;
        }
        let (dx, dy) = (self.b[0] - self.a[0], self.b[1] - self.a[1]);
        let inv_len2 = 1.0 / (dx * dx + dy * dy).max(1e-6);
        let reach = self.max_reach();
        if reach <= 0.0 {
            return;
        }
        let reach2 = reach * reach;
        let has_dy = dy.abs() >= 1e-4;
        let inv_dy = if has_dy { 1.0 / dy } else { 0.0 };
        let (seg_x0, seg_x1) = (
            self.a[0] + dx.min(0.0) - reach - 1.0,
            self.a[0] + dx.max(0.0) + reach + 1.0,
        );
        let dt_dx = dx * inv_len2;
        let dhw = self.hw1 - self.hw0;
        for y in r.y0..r.y1 {
            let py = y as f32 + 0.5 - self.a[1];
            let (x_lo, x_hi) = if has_dy {
                let ta = (py - reach) * inv_dy;
                let tb = (py + reach) * inv_dy;
                let u_lo = ta.min(tb);
                let u_hi = ta.max(tb);
                if u_hi < 0.0 || u_lo > 1.0 {
                    continue;
                }
                let t0 = u_lo.clamp(0.0, 1.0);
                let t1 = u_hi.clamp(0.0, 1.0);
                let px_a = dx * t0;
                let px_b = dx * t1;
                let fx0 = (self.a[0] + px_a.min(px_b) - reach - 0.5).floor() as i32;
                let fx1 = (self.a[0] + px_a.max(px_b) + reach + 0.5).ceil() as i32;
                (fx0.max(r.x0), fx1.min(r.x1))
            } else {
                if py.abs() >= reach {
                    continue;
                }
                ((seg_x0.floor() as i32).max(r.x0), (seg_x1.ceil() as i32).min(r.x1))
            };
            if x_lo >= x_hi {
                continue;
            }
            let row = &mut chunk[(y - y_base) as usize * stride..][..stride];
            let bayer = &SPRITE_DITHER_Q8[(y as usize) & 3];
            let mut px = x_lo as f32 + 0.5 - self.a[0];
            let mut t_raw = (px * dx + py * dy) * inv_len2;
            if self.soft {
                for x in x_lo..x_hi {
                    let t = t_raw.clamp(0.0, 1.0);
                    let ex = px - dx * t;
                    let ey = py - dy * t;
                    let d2 = ex * ex + ey * ey;
                    if d2 < reach2 {
                        let hw = (self.hw0 + dhw * t).max(0.3);
                        let ih = 1.0 / hw;
                        let a = self.ramp_at(t) * exp_neg(d2 * ih * ih);
                        if a > 0.002 {
                            let c_n = [
                                (self.c0_n[0] + self.dc_n[0] * t) * a,
                                (self.c0_n[1] + self.dc_n[1] * t) * a,
                                (self.c0_n[2] + self.dc_n[2] * t) * a,
                            ];
                            let o = x as usize * 4;
                            screen_store_norm_q8(&mut row[o..o + 3], c_n, bayer[(x as usize) & 3]);
                        }
                    }
                    px += 1.0;
                    t_raw += dt_dx;
                }
            } else {
                for x in x_lo..x_hi {
                    let t = t_raw.clamp(0.0, 1.0);
                    let ex = px - dx * t;
                    let ey = py - dy * t;
                    let d2 = ex * ex + ey * ey;
                    if d2 < reach2 {
                        let hw_p = self.hw0 + dhw * t + 0.5;
                        if d2 < hw_p * hw_p {
                            let cov = (hw_p - d2.sqrt()).min(1.0);
                            let a = self.ramp_at(t) * cov;
                            if a > 0.002 {
                                let c_n = [
                                    (self.c0_n[0] + self.dc_n[0] * t) * a,
                                    (self.c0_n[1] + self.dc_n[1] * t) * a,
                                    (self.c0_n[2] + self.dc_n[2] * t) * a,
                                ];
                                let o = x as usize * 4;
                                screen_store_norm_q8(&mut row[o..o + 3], c_n, bayer[(x as usize) & 3]);
                            }
                        }
                    }
                    px += 1.0;
                    t_raw += dt_dx;
                }
            }
        }
    }
}

impl Glow {
    #[inline(always)]
    fn coarse_step(&self) -> i32 {
        if self.flare > 0.0 {
            return 1;
        }
        if self.r >= 24.0 {
            4
        } else if self.r >= 10.0 {
            2
        } else {
            1
        }
    }

    #[inline(always)]
    fn thin(&self) -> f32 {
        if self.spike > 0.0 { self.spike } else { (self.r * 0.35).max(0.55) }
    }

    /// Tight radial support where `alpha * exp(-(d/r)^2) > 0.002`, capped at `3r`.
    #[inline]
    fn core_reach(&self) -> f32 {
        if self.alpha <= 0.002 {
            return 0.0;
        }
        let k = (self.alpha * 500.0).ln().max(0.0).sqrt().min(3.0);
        let pad = self.coarse_step() as f32 + 0.5;
        self.r * k + pad
    }

    /// Splits a cross flare (`+`) into 3 disjoint narrow boxes instead of one huge empty square.
    fn boxes(&self, w: u32, h: u32, out: &mut Vec<DirtyRect>) {
        if self.alpha <= 0.002 {
            return;
        }
        let rc = self.core_reach();
        if self.flare <= 0.0 {
            if let Some(r) = clip_rect(self.c[0] - rc, self.c[1] - rc, self.c[0] + rc, self.c[1] + rc, w, h) {
                out.push(r);
            }
            return;
        }
        let arm_half = self.thin() * 2.55 + 1.0;
        let bar_h = rc.max(arm_half);
        let fl = self.flare + 1.0;
        if fl <= bar_h + 2.0 {
            let e = fl.max(bar_h);
            if let Some(r) = clip_rect(self.c[0] - e, self.c[1] - e, self.c[0] + e, self.c[1] + e, w, h) {
                out.push(r);
            }
            return;
        }
        // Horizontal bar covering the core + horizontal flare arms.
        let hy0 = (self.c[1] - bar_h).floor() as i32;
        let hy1 = (self.c[1] + bar_h).ceil() as i32 + 1;
        let hx0 = (self.c[0] - fl).floor() as i32;
        let hx1 = (self.c[0] + fl).ceil() as i32 + 1;
        let push_i = |x0: i32, y0: i32, x1: i32, y1: i32, dst: &mut Vec<DirtyRect>| {
            let r = DirtyRect {
                x0: x0.clamp(0, w as i32),
                y0: y0.clamp(0, h as i32),
                x1: x1.clamp(0, w as i32),
                y1: y1.clamp(0, h as i32),
            };
            if !r.is_empty() {
                dst.push(r);
            }
        };
        push_i(hx0, hy0, hx1, hy1, out);
        // Top & bottom vertical flare arms (strictly disjoint from the horizontal bar).
        let vx0 = (self.c[0] - arm_half).floor() as i32;
        let vx1 = (self.c[0] + arm_half).ceil() as i32 + 1;
        let vy0 = (self.c[1] - fl).floor() as i32;
        let vy1 = (self.c[1] + fl).ceil() as i32 + 1;
        if vy0 < hy0 {
            push_i(vx0, vy0, vx1, hy0, out);
        }
        if vy1 > hy1 {
            push_i(vx0, hy1, vx1, vy1, out);
        }
    }

    fn draw_coarse_radial(&self, chunk: &mut [u8], stride: usize, y_base: i32, r: DirtyRect, step: i32) {
        let inv_r2 = 1.0 / (self.r * self.r).max(0.05);
        let c_n = [self.color[0] * (1.0 / 255.0), self.color[1] * (1.0 / 255.0), self.color[2] * (1.0 / 255.0)];
        let mask = !(step - 1);
        let ex0 = r.x0 & mask;
        let ex1 = (r.x1 + step - 1) & mask;
        let nx = ((ex1 - ex0) / step) as usize;
        if nx == 0 {
            return;
        }
        let ey0 = r.y0 & mask;
        let ey1 = (r.y1 + step - 1) & mask;
        let step_f = step as f32;
        let inv_step = 1.0 / step_f;

        const STACK_N: usize = 128;
        let mut top_s = [0.0f32; STACK_N];
        let mut bot_s = [0.0f32; STACK_N];
        let mut top_h = Vec::new();
        let mut bot_h = Vec::new();
        let (mut top, mut bot): (&mut [f32], &mut [f32]) = if nx < STACK_N {
            (&mut top_s[..=nx], &mut bot_s[..=nx])
        } else {
            top_h.resize(nx + 1, 0.0);
            bot_h.resize(nx + 1, 0.0);
            (&mut top_h, &mut bot_h)
        };

        let eval_row = |gy: i32, out: &mut [f32]| {
            let dy = gy as f32 + 0.5 - self.c[1];
            let dy2 = dy * dy * inv_r2;
            if dy2 >= 9.0 {
                out.fill(0.0);
                return;
            }
            let mut dx = ex0 as f32 + 0.5 - self.c[0];
            for slot in out.iter_mut() {
                let d2 = dx * dx * inv_r2 + dy2;
                let a = if d2 < 9.0 { exp_neg(d2) * self.alpha } else { 0.0 };
                *slot = if a > 0.002 { a } else { 0.0 };
                dx += step_f;
            }
        };
        eval_row(ey0, top);

        let mut ey = ey0;
        let shift = if step == 4 { 2 } else { 1 };
        let cr_s = c_n[0] * 65536.0;
        let cg_s = c_n[1] * 65536.0;
        let cb_s = c_n[2] * 65536.0;
        while ey < ey1 {
            eval_row(ey + step, bot);
            let gy_lo = ey.max(r.y0);
            let gy_hi = (ey + step).min(r.y1);
            for gy in gy_lo..gy_hi {
                let wy = (gy - ey) as f32 * inv_step;
                let wy0 = 1.0 - wy;
                let row = &mut chunk[(gy - y_base) as usize * stride..][..stride];
                let bayer = &SPRITE_DITHER_Q8[(gy as usize) & 3];
                for k in 0..nx {
                    let t0 = top[k];
                    let t1 = top[k + 1];
                    let b0 = bot[k];
                    let b1 = bot[k + 1];
                    if t0 + t1 + b0 + b1 == 0.0 {
                        continue;
                    }
                    let a0 = (t0 * wy0 + b0 * wy).min(1.0);
                    let a1 = (t1 * wy0 + b1 * wy).min(1.0);
                    let r0 = (a0 * cr_s).min(65536.0) as i32;
                    let g0 = (a0 * cg_s).min(65536.0) as i32;
                    let bl0 = (a0 * cb_s).min(65536.0) as i32;
                    let dr = ((a1 * cr_s).min(65536.0) as i32 - r0) >> shift;
                    let dg = ((a1 * cg_s).min(65536.0) as i32 - g0) >> shift;
                    let dbl = ((a1 * cb_s).min(65536.0) as i32 - bl0) >> shift;
                    let gx_base = ex0 + (k as i32) * step;
                    let gx_lo = gx_base.max(r.x0);
                    let gx_hi = (gx_base + step).min(r.x1);
                    let off_s = gx_lo - gx_base;
                    let mut cr = r0 + dr * off_s;
                    let mut cg = g0 + dg * off_s;
                    let mut cb = bl0 + dbl * off_s;
                    for gx in gx_lo..gx_hi {
                        let (qr, qg, qb) = ((cr + 128) >> 8, (cg + 128) >> 8, (cb + 128) >> 8);
                        if (qr | qg | qb) > 0 {
                            let o = gx as usize * 4;
                            screen_store_q8(&mut row[o..o + 3], qr, qg, qb, bayer[(gx as usize) & 3]);
                        }
                        cr += dr;
                        cg += dg;
                        cb += dbl;
                    }
                }
            }
            std::mem::swap(&mut top, &mut bot);
            ey += step;
        }
    }

    fn draw(&self, chunk: &mut [u8], stride: usize, y_base: i32, r: DirtyRect) {
        if self.alpha <= 0.002 {
            return;
        }
        let step = self.coarse_step();
        if step > 1 {
            self.draw_coarse_radial(chunk, stride, y_base, r, step);
            return;
        }
        let inv_r2 = 1.0 / (self.r * self.r).max(0.05);
        let c_n = [self.color[0] * (1.0 / 255.0), self.color[1] * (1.0 / 255.0), self.color[2] * (1.0 / 255.0)];
        if self.flare <= 0.0 {
            let rc = self.core_reach();
            let rc2 = rc * rc;
            for y in r.y0..r.y1 {
                let dy = y as f32 + 0.5 - self.c[1];
                let rem = rc2 - dy * dy;
                if rem <= 0.0 {
                    continue;
                }
                let hx = rem.sqrt();
                let x_lo = ((self.c[0] - hx - 0.5).floor() as i32).max(r.x0);
                let x_hi = ((self.c[0] + hx + 0.5).ceil() as i32).min(r.x1);
                if x_lo >= x_hi {
                    continue;
                }
                let dy2 = dy * dy * inv_r2;
                let row = &mut chunk[(y - y_base) as usize * stride..][..stride];
                let bayer = &SPRITE_DITHER_Q8[(y as usize) & 3];
                let mut dx = x_lo as f32 + 0.5 - self.c[0];
                for x in x_lo..x_hi {
                    let d2 = dx * dx * inv_r2 + dy2;
                    if d2 < 9.0 {
                        let a = exp_neg(d2) * self.alpha;
                        if a > 0.002 {
                            let o = x as usize * 4;
                            screen_store_norm_q8(&mut row[o..o + 3], [c_n[0] * a, c_n[1] * a, c_n[2] * a], bayer[(x as usize) & 3]);
                        }
                    }
                    dx += 1.0;
                }
            }
            return;
        }
        let thin = self.thin();
        let inv_flare = 1.0 / self.flare;
        for y in r.y0..r.y1 {
            let dy = y as f32 + 0.5 - self.c[1];
            let dy2 = dy * dy * inv_r2;
            let ky = (1.0 - dy.abs() * inv_flare).max(0.0);
            let ky3 = ky * ky * ky;
            let inv_vy = 1.0 / (thin * (0.5 + 0.5 * ky));
            let row = &mut chunk[(y - y_base) as usize * stride..][..stride];
            let bayer = &SPRITE_DITHER_Q8[(y as usize) & 3];
            let mut dx = r.x0 as f32 + 0.5 - self.c[0];
            for x in r.x0..r.x1 {
                let d2 = dx * dx * inv_r2 + dy2;
                let mut v = if d2 < 9.0 { exp_neg(d2) } else { 0.0 };
                let kx = (1.0 - dx.abs() * inv_flare).max(0.0);
                if kx > 0.0 {
                    let qx = dy / (thin * (0.5 + 0.5 * kx));
                    v += 0.75 * kx * kx * kx * exp_neg(qx * qx);
                }
                if ky3 > 0.0 {
                    let qy = dx * inv_vy;
                    v += 0.75 * ky3 * exp_neg(qy * qy);
                }
                let a = v.min(1.0) * self.alpha;
                if a > 0.002 {
                    let o = x as usize * 4;
                    screen_store_norm_q8(&mut row[o..o + 3], [c_n[0] * a, c_n[1] * a, c_n[2] * a], bayer[(x as usize) & 3]);
                }
                dx += 1.0;
            }
        }
    }
}

impl Ring {
    fn boxes(&self, w: u32, h: u32, out: &mut Vec<DirtyRect>) {
        let (ex, ey) = (self.rx + self.hw + 1.5, self.ry + self.hw + 1.5);
        if let Some(r) = clip_rect(self.c[0] - ex, self.c[1] - ey, self.c[0] + ex, self.c[1] + ey, w, h) {
            out.push(r);
        }
    }

    fn draw(&self, chunk: &mut [u8], stride: usize, y_base: i32, r: DirtyRect) {
        if self.alpha <= 0.002 {
            return;
        }
        let (irx2, iry2) = (1.0 / (self.rx * self.rx).max(0.25), 1.0 / (self.ry * self.ry).max(0.25));
        let m = self.hw + 0.75;
        let rx_out = self.rx + m;
        let ry_out = self.ry + m;
        let inv_ry_out = 1.0 / ry_out.max(1e-3);
        // Inner skip ellipse where `q <= 1 - m / ry` guarantees `dist = (1 - q)/|∇q| >= m`.
        let inner_s = if self.ry > m + 1.0 { 1.0 - m / self.ry } else { 0.0 };
        let rx_in = self.rx * inner_s;
        let ry_in = self.ry * inner_s;
        let inv_ry_in = if ry_in > 0.5 { 1.0 / ry_in } else { 0.0 };
        let c_n = [self.color[0] * (1.0 / 255.0), self.color[1] * (1.0 / 255.0), self.color[2] * (1.0 / 255.0)];
        let hw_p = self.hw + 0.5;

        for y in r.y0..r.y1 {
            let dy = y as f32 + 0.5 - self.c[1];
            let ny_o = dy * inv_ry_out;
            if ny_o * ny_o >= 1.0 {
                continue;
            }
            let xo = rx_out * (1.0 - ny_o * ny_o).sqrt();
            let xi = if inv_ry_in > 0.0 {
                let ny_i = dy * inv_ry_in;
                if ny_i * ny_i < 1.0 {
                    rx_in * (1.0 - ny_i * ny_i).sqrt()
                } else {
                    0.0
                }
            } else {
                0.0
            };
            let spans: [(f32, f32); 2] = if xi > 1.0 {
                [(self.c[0] - xo, self.c[0] - xi), (self.c[0] + xi, self.c[0] + xo)]
            } else {
                [(self.c[0] - xo, self.c[0] + xo), (1.0, 0.0)]
            };
            let dy2_iry2 = dy * dy * iry2;
            let gy = dy * iry2;
            let gy2 = gy * gy;
            let row = &mut chunk[(y - y_base) as usize * stride..][..stride];
            let bayer = &SPRITE_DITHER_Q8[(y as usize) & 3];
            for (lo, hi) in spans {
                if lo >= hi {
                    continue;
                }
                let x_lo = ((lo - 0.5).floor() as i32).max(r.x0);
                let x_hi = ((hi + 0.5).ceil() as i32).min(r.x1);
                let mut dx = x_lo as f32 + 0.5 - self.c[0];
                for x in x_lo..x_hi {
                    let q = (dx * dx * irx2 + dy2_iry2).sqrt();
                    let gx = dx * irx2;
                    let g = (gx * gx + gy2).sqrt() / q.max(1e-3);
                    let dist = (q - 1.0).abs() / g.max(1e-4);
                    let cov = (hw_p - dist).clamp(0.0, 1.0);
                    let a = cov * self.alpha;
                    if a > 0.002 {
                        let o = x as usize * 4;
                        screen_store_norm_q8(&mut row[o..o + 3], [c_n[0] * a, c_n[1] * a, c_n[2] * a], bayer[(x as usize) & 3]);
                    }
                    dx += 1.0;
                }
            }
        }
    }
}

/// 512-entry LUT for `0.37 * u^0.55 * (1 - 0.27 * u)` indexed by `t = sqrt(u)` over `t ∈ [0, 1.1]`.
/// Eliminates per-pixel `powf(0.55)` inside `Petal::draw` with `< 1e-5` max error.
const PETAL_LUT_N: usize = 512;
const PETAL_LUT_MAX_T: f32 = 1.1;

fn petal_hw_lut() -> &'static [f32; PETAL_LUT_N + 2] {
    static LUT: OnceLock<[f32; PETAL_LUT_N + 2]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut out = [0.0f32; PETAL_LUT_N + 2];
        for (i, slot) in out.iter_mut().enumerate() {
            let t = (i.min(PETAL_LUT_N) as f32) * (PETAL_LUT_MAX_T / PETAL_LUT_N as f32);
            let u = t * t;
            *slot = 0.37 * u.powf(0.55) * (1.0 - 0.27 * u);
        }
        out
    })
}

impl Petal {
    #[inline(always)]
    fn axes(&self) -> (f32, f32, f32) {
        // Never fully edge-on: a petal is curved, so it keeps some width as it flips.
        let lu = self.len * self.fu.abs().max(0.28);
        let lv = self.len * self.fv.abs().max(0.28);
        (lu, lv, lu.min(lv))
    }

    fn boxes(&self, w: u32, h: u32, out: &mut Vec<DirtyRect>) {
        let (s, c) = self.roll;
        let (lu, lv, unit_px) = self.axes();
        let pad_u = 0.65 / unit_px;
        let ha = (0.5 + pad_u) * lu;
        let hb = (0.25 + pad_u) * lv;
        let ex = ha * c.abs() + hb * s.abs() + 1.0;
        let ey = ha * s.abs() + hb * c.abs() + 1.0;
        if let Some(r) = clip_rect(self.c[0] - ex, self.c[1] - ey, self.c[0] + ex, self.c[1] + ey, w, h) {
            out.push(r);
        }
    }

    /// Signed distance-like value of the petal outline in local units (`< 0` inside): an obovate
    /// blade from the stem (`u = 0`) to two rounded lobes split by the notch at `u = 1`.
    #[cfg(test)]
    fn shape(u: f32, v: f32) -> f32 {
        let av = v.abs();
        let hw = 0.37 * u.max(0.0).powf(0.55) * (1.0 - 0.27 * u);
        let side = av - hw;
        let stem = -u;
        let top = 1.0 - 0.32 * (av / 0.28).powi(3) - 0.17 * (1.0 - av / 0.085).max(0.0);
        side.max(stem).max(u - top)
    }

    fn draw(&self, chunk: &mut [u8], stride: usize, y_base: i32, r: DirtyRect) {
        let (s, c) = self.roll;
        let (lu, lv, unit_px) = self.axes();
        let inv_lu = (if self.fu < 0.0 { -1.0 } else { 1.0 }) / lu;
        let inv_lv = 1.0 / lv;
        let edge_px = (0.10 * unit_px).max(1.1);
        let inv_edge_px = 1.0 / edge_px;
        let facing = (self.fu * self.fv).abs();
        let shade = (0.62 + 0.38 * facing) * if self.fu * self.fv < 0.0 { 0.86 } else { 1.0 };
        let base_s = palette::scale(self.base, shade);
        let light_s = palette::scale(self.light, shade);
        let vein_s = palette::scale(self.vein, shade);
        let rim_k = 0.55 * (0.55 + 0.45 * facing);
        let pad_u = 0.65 / unit_px;
        let ha = (0.5 + pad_u) * lu;
        let hb = (0.25 + pad_u) * lv;
        let u_min = -pad_u;
        let u_max = 1.0 + pad_u;
        let v_max = 0.25 + pad_u;
        let lut = petal_hw_lut();
        const LUT_SCALE: f32 = PETAL_LUT_N as f32 / PETAL_LUT_MAX_T;
        const INV_028: f32 = 1.0 / 0.28;
        const INV_0085: f32 = 1.0 / 0.085;
        const INV_003_SQ: f32 = 1.0 / (0.03 * 0.03);
        let du_dx = c * inv_lu;
        let dv_dx = -s * inv_lv;

        // Helper: intersect `[lo, hi]` with `|coeff * dx + offset| <= lim`.
        let clip_axis = |lo: &mut f32, hi: &mut f32, coeff: f32, offset: f32, lim: f32| -> bool {
            if coeff.abs() < 1e-6 {
                return offset.abs() <= lim;
            }
            let a = (-lim - offset) / coeff;
            let b = (lim - offset) / coeff;
            *lo = (*lo).max(a.min(b));
            *hi = (*hi).min(a.max(b));
            *lo <= *hi
        };

        for y in r.y0..r.y1 {
            let dy = y as f32 + 0.5 - self.c[1];
            let mut dx_lo = r.x0 as f32 + 0.5 - self.c[0];
            let mut dx_hi = (r.x1 - 1) as f32 + 0.5 - self.c[0];
            if !clip_axis(&mut dx_lo, &mut dx_hi, c, dy * s, ha) || !clip_axis(&mut dx_lo, &mut dx_hi, -s, dy * c, hb) {
                continue;
            }
            let x_lo = ((self.c[0] + dx_lo - 0.5).floor() as i32).max(r.x0);
            let x_hi = ((self.c[0] + dx_hi + 0.5).ceil() as i32).min(r.x1);
            if x_lo >= x_hi {
                continue;
            }
            let row = &mut chunk[(y - y_base) as usize * stride..][..stride];
            let bayer = &SPRITE_DITHER_BIAS[(y as usize) & 3];
            let dx0 = x_lo as f32 + 0.5 - self.c[0];
            let mut u = (dx0 * c + dy * s) * inv_lu + 0.5;
            let mut v = (-dx0 * s + dy * c) * inv_lv;
            for x in x_lo..x_hi {
                let av = v.abs();
                if u >= u_min && u <= u_max && av <= v_max {
                    let hw = if u <= 0.0 {
                        0.0
                    } else {
                        let f = (u.sqrt() * LUT_SCALE).min(PETAL_LUT_N as f32);
                        let i = f as usize;
                        lut[i] + (lut[i + 1] - lut[i]) * (f - i as f32)
                    };
                    let side = av - hw;
                    let stem = -u;
                    let r_av = av * INV_028;
                    let top = 1.0 - 0.32 * (r_av * r_av * r_av) - 0.17 * (1.0 - av * INV_0085).max(0.0);
                    let sd_px = side.max(stem).max(u - top) * unit_px;
                    let cov = (0.5 - sd_px).clamp(0.0, 1.0);
                    if cov > 0.0 {
                        let mut col = mix(base_s, light_s, (u * 0.75).clamp(0.0, 1.0));
                        if self.vein_k > 0.0 && v * v < 0.011 {
                            let vw = exp_neg(v * v * INV_003_SQ) * smoothstep(0.05, 0.22, u) * (1.0 - smoothstep(0.5, 0.78, u));
                            col = mix(col, vein_s, self.vein_k * vw);
                        }
                        // Moonlit pearl rim along the outline.
                        let ew = (1.0 + sd_px * inv_edge_px).clamp(0.0, 1.0);
                        col = mix(col, self.pearl, rim_k * ew);
                        let a = cov * self.alpha;
                        let o = x as usize * 4;
                        let p = &mut row[o..o + 3];
                        let bias = bayer[(x as usize) & 3];
                        let dr = f32::from(p[2]);
                        let dg = f32::from(p[1]);
                        let db = f32::from(p[0]);
                        p[2] = (dr + (col[0] - dr) * a + bias).clamp(0.0, 255.0) as u8;
                        p[1] = (dg + (col[1] - dg) * a + bias).clamp(0.0, 255.0) as u8;
                        p[0] = (db + (col[2] - db) * a + bias).clamp(0.0, 255.0) as u8;
                    }
                }
                u += du_dx;
                v += dv_dx;
            }
        }
    }
}

impl Sprite {
    fn boxes(&self, w: u32, h: u32, out: &mut Vec<DirtyRect>) {
        match self {
            Sprite::Line(l) => l.boxes(w, h, out),
            Sprite::Glow(g) => g.boxes(w, h, out),
            Sprite::Ring(r) => r.boxes(w, h, out),
            Sprite::Petal(p) => p.boxes(w, h, out),
        }
    }

    fn draw(&self, chunk: &mut [u8], stride: usize, y_base: i32, r: DirtyRect) {
        match self {
            Sprite::Line(l) => l.draw(chunk, stride, y_base, r),
            Sprite::Glow(g) => g.draw(chunk, stride, y_base, r),
            Sprite::Ring(x) => x.draw(chunk, stride, y_base, r),
            Sprite::Petal(p) => p.draw(chunk, stride, y_base, r),
        }
    }
}

// ---------------------------------------------------------------------------
// Shared scene core: cached backdrop + tile-bitmask dirty-rect sprite compositing
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct BackdropKey {
    w: u32,
    h: u32,
    color: LiveColor,
    accent: [u8; 3],
    hue_step: i32,
}

/// Restore / sprite work below this many pixels stays on the calling thread (avoids waking
/// 7 helper threads for light sparse sprite frames like Sakura Night and Twilight Comets).
const POOL_MIN_PX: i64 = 340_000;

/// Up to 256 tile columns per tile row (`4 × u64` = 32 bytes/row; 16 px tiles cover 4K width).
type TileRowMask = [u64; 4];
const TILE_WORDS: usize = 4;
const MAX_TILE_COLS: usize = TILE_WORDS * 64;

#[inline]
fn set_tile_span(row: &mut TileRowMask, c0: usize, c1: usize) {
    let w0 = c0 >> 6;
    let w1 = c1 >> 6;
    let lo_mask = u64::MAX << (c0 & 63);
    let hi_mask = u64::MAX >> (63 - (c1 & 63));
    if w0 == w1 {
        row[w0] |= lo_mask & hi_mask;
    } else {
        row[w0] |= lo_mask;
        for w in &mut row[w0 + 1..w1] {
            *w = u64::MAX;
        }
        row[w1] |= hi_mask;
    }
}

#[inline]
fn tile_row_count(row: &TileRowMask) -> u32 {
    row[0].count_ones() + row[1].count_ones() + row[2].count_ones() + row[3].count_ones()
}

/// Call `f(c0, c1)` for every contiguous half-open run `[c0, c1)` of set bits in `row`.
#[inline]
fn for_each_run(row: &TileRowMask, mut f: impl FnMut(usize, usize)) {
    let mut run_start: Option<usize> = None;
    for (wi, &word_init) in row.iter().enumerate() {
        let base = wi * 64;
        let mut word = word_init;
        if let Some(st) = run_start {
            if word == u64::MAX {
                continue;
            }
            if word & 1 != 0 {
                let len = (!word).trailing_zeros() as usize;
                f(st, base + len);
                run_start = None;
                word &= !((1u64 << len) - 1);
            } else {
                f(st, base);
                run_start = None;
            }
        }
        while word != 0 {
            let b0 = word.trailing_zeros() as usize;
            let shifted = word >> b0;
            let len = (!shifted).trailing_zeros().min(64 - b0 as u32) as usize;
            let b1 = b0 + len;
            if b1 == 64 {
                run_start = Some(base + b0);
                break;
            }
            f(base + b0, base + b1);
            word &= !(((1u64 << len) - 1) << b0);
        }
    }
    if let Some(st) = run_start {
        f(st, MAX_TILE_COLS);
    }
}

struct SceneCore {
    key: Option<BackdropKey>,
    /// Dithered backdrop, BGRA bytes, row-major.
    backdrop: Vec<u8>,
    /// Tile grid dimensions & per-row bitmasks of previous / current / dirty frames.
    tile: usize,
    tiles_x: usize,
    tiles_y: usize,
    has_prev: bool,
    cur_tiles: Vec<TileRowMask>,
    prev_tiles: Vec<TileRowMask>,
    dirty_tiles: Vec<TileRowMask>,
    color: LiveColor,
    accent: [u8; 3],
}

impl SceneCore {
    fn new() -> Self {
        Self {
            key: None,
            backdrop: Vec::new(),
            tile: 16,
            tiles_x: 0,
            tiles_y: 0,
            has_prev: false,
            cur_tiles: Vec::new(),
            prev_tiles: Vec::new(),
            dirty_tiles: Vec::new(),
            color: LiveColor::Default,
            accent: [0, 120, 215],
        }
    }

    /// The backdrop key of this frame (`accent` only matters for `Follow Accent`).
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

    /// Rebuild the backdrop when the key changed; `row(y, acc)` fills one row of float colour.
    fn ensure_backdrop(&mut self, key: BackdropKey, row: &(dyn Fn(usize, &mut [Rgb]) + Sync)) {
        if self.has_backdrop(key) {
            return;
        }
        self.key = Some(key);
        self.has_prev = false;
        let (iw, ih) = (key.w as usize, key.h as usize);
        let mut tile = if iw <= 1024 { 8 } else { 16 };
        while iw.div_ceil(tile) > MAX_TILE_COLS {
            tile *= 2;
        }
        self.tile = tile;
        self.tiles_x = iw.div_ceil(tile);
        self.tiles_y = ih.div_ceil(tile);
        self.cur_tiles.resize(self.tiles_y, [0; TILE_WORDS]);
        self.prev_tiles.resize(self.tiles_y, [0; TILE_WORDS]);
        self.dirty_tiles.resize(self.tiles_y, [0; TILE_WORDS]);
        self.prev_tiles.fill([0; TILE_WORDS]);

        let stride = iw * 4;
        self.backdrop.resize(stride * ih, 255);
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
                row(y, &mut acc);
                for (x, (p, c)) in out.as_chunks_mut::<4>().0.iter_mut().zip(&acc).enumerate() {
                    let d = dither(x, y);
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

    /// Composite `sprites` over the cached backdrop using tight tile-bitmask dirty tracking.
    fn render(&mut self, dst: &mut [u8], w: u32, h: u32, sprites: &[Sprite], incremental: bool) -> LiveDirty {
        let (iw, ih) = (w as usize, h as usize);
        let stride = iw * 4;
        let tile = self.tile;
        let (tx, ty) = (self.tiles_x, self.tiles_y);

        let mut items: Vec<(u32, DirtyRect)> = Vec::with_capacity(sprites.len() * 2);
        let mut tmp = Vec::with_capacity(32);
        self.cur_tiles.fill([0; TILE_WORDS]);

        for (i, s) in sprites.iter().enumerate() {
            tmp.clear();
            s.boxes(w, h, &mut tmp);
            for &r in &tmp {
                items.push((i as u32, r));
                let c0 = (r.x0 as usize) / tile;
                let c1 = ((r.x1 as usize - 1) / tile).min(tx - 1);
                let r0 = (r.y0 as usize) / tile;
                let r1 = ((r.y1 as usize - 1) / tile).min(ty - 1);
                for row_mask in &mut self.cur_tiles[r0..=r1] {
                    set_tile_span(row_mask, c0, c1);
                }
            }
        }

        let inc = incremental && self.has_prev;
        let mut rects: Vec<DirtyRect> = Vec::new();
        let mut work_px: i64 = 0;

        if inc {
            for tr in 0..ty {
                let mut m = [0u64; TILE_WORDS];
                for wi in 0..TILE_WORDS {
                    m[wi] = self.cur_tiles[tr][wi] | self.prev_tiles[tr][wi];
                }
                self.dirty_tiles[tr] = m;
                let cnt = tile_row_count(&m);
                if cnt == 0 {
                    continue;
                }
                let y0 = (tr * tile) as i32;
                let y1 = ((tr + 1) * tile).min(ih) as i32;
                let rh = i64::from(y1 - y0);
                for_each_run(&m, |c0, c1| {
                    let x0 = (c0 * tile) as i32;
                    let x1 = (c1 * tile).min(iw) as i32;
                    work_px += i64::from(x1 - x0) * rh;
                    // Merge vertically if the previous tile row ended with an identical `[x0, x1)` run.
                    if let Some(prev) = rects.iter_mut().rev().take(16).find(|p| p.y1 == y0 && p.x0 == x0 && p.x1 == x1) {
                        prev.y1 = y1;
                    } else {
                        rects.push(DirtyRect { x0, y0, x1, y1 });
                    }
                });
            }
        } else {
            work_px = (iw * ih) as i64;
        }

        let backdrop = &self.backdrop;
        let dirty_tiles = &self.dirty_tiles;
        let items_ref = &items;

        let render_band = |y0: usize, y1: usize, chunk: &mut [u8]| {
            let (cy0, cy1) = (y0 as i32, y1 as i32);
            if inc {
                let tr0 = y0 / tile;
                let tr1 = y1.div_ceil(tile).min(ty);
                for (tr, mask) in dirty_tiles.iter().enumerate().take(tr1).skip(tr0) {
                    if mask[0] | mask[1] | mask[2] | mask[3] == 0 {
                        continue;
                    }
                    let ra = (tr * tile).max(y0);
                    let rb = ((tr + 1) * tile).min(y1);
                    for_each_run(mask, |c0, c1| {
                        let a = c0 * tile * 4;
                        let b = (c1 * tile).min(iw) * 4;
                        for y in ra..rb {
                            let src = y * stride;
                            let dsto = (y - y0) * stride;
                            chunk[dsto + a..dsto + b].copy_from_slice(&backdrop[src + a..src + b]);
                        }
                    });
                }
            } else {
                chunk.copy_from_slice(&backdrop[y0 * stride..y1 * stride]);
            }
            for (si, r) in items_ref {
                if r.y0 < cy1 && r.y1 > cy0 {
                    let clipped = DirtyRect { x0: r.x0, x1: r.x1, y0: r.y0.max(cy0), y1: r.y1.min(cy1) };
                    sprites[*si as usize].draw(chunk, stride, cy0, clipped);
                }
            }
        };

        let pool = live_pool();
        if work_px < POOL_MIN_PX || ih < 64 {
            // Fast single-threaded path directly on `dst`: zero mutexes, zero worker wakeups.
            render_band(0, ih, &mut dst[..ih * stride]);
        } else {
            // Balance work across active dirty tile rows so idle screen regions never waste threads.
            let max_parts = pool.workers().min(ih / 16).max(1);
            let desired_parts = if inc {
                ((work_px / 110_000) as usize).clamp(2, max_parts)
            } else {
                max_parts
            };
            let spans: Vec<(usize, usize)> = if inc {
                let target = (work_px / desired_parts as i64).max(1);
                let mut out = Vec::with_capacity(desired_parts);
                let mut cur_start: Option<usize> = None;
                let mut cur_acc = 0i64;
                for (tr, mask) in dirty_tiles.iter().enumerate() {
                    let cnt = i64::from(tile_row_count(mask));
                    if cnt == 0 {
                        continue;
                    }
                    let row_px = cnt * (tile * tile) as i64;
                    let ry0 = tr * tile;
                    if cur_start.is_none() {
                        cur_start = Some(ry0);
                    }
                    cur_acc += row_px;
                    if cur_acc >= target && out.len() + 1 < desired_parts {
                        let s = cur_start.take().unwrap();
                        let e = ((tr + 1) * tile).min(ih);
                        out.push((s, e));
                        cur_acc = 0;
                    }
                }
                if let Some(s) = cur_start {
                    // Extend to the last non-empty tile row.
                    let last_tr = dirty_tiles
                        .iter()
                        .rposition(|m| m[0] | m[1] | m[2] | m[3] != 0)
                        .unwrap_or(ty - 1);
                    let e = ((last_tr + 1) * tile).min(ih);
                    if e > s {
                        out.push((s, e));
                    }
                }
                out
            } else {
                let per = ih.div_ceil(desired_parts);
                (0..desired_parts).map(|i| (i * per, ((i + 1) * per).min(ih))).filter(|s| s.0 < s.1).collect()
            };

            if spans.len() <= 1 {
                if let Some(&(y0, y1)) = spans.first() {
                    render_band(y0, y1, &mut dst[y0 * stride..y1 * stride]);
                }
            } else {
                let jobs = split_rows(&mut dst[..ih * stride], stride, &spans);
                let job = |i: usize| {
                    let mut g = lock(&jobs[i]);
                    let (y0, y1, ref mut chunk) = *g;
                    render_band(y0, y1, chunk);
                };
                pool.run(jobs.len(), &job);
            }
        }

        std::mem::swap(&mut self.prev_tiles, &mut self.cur_tiles);
        self.has_prev = true;
        if inc {
            LiveDirty::Rects(rects)
        } else {
            LiveDirty::Full
        }
    }
}

/// Crisp pinpoint star into row `y` of float colour: a tight Gaussian core (σ ≈ 0.45–0.8 px, at
/// any resolution) and, with `glint > 0`, a tiny 4-point diamond glint of that arm length (px).
fn paint_star(acc: &mut [Rgb], y: usize, st: &BgStar, glint: f32) {
    let reach = if glint > 0.0 { glint + 1.0 } else { 2.0 };
    let dy = y as f32 + 0.5 - st.y;
    if dy.abs() > reach {
        return;
    }
    let sigma = 0.42 + 0.38 * st.lum.min(1.0);
    let inv = 1.0 / (2.0 * sigma * sigma);
    let x0 = (st.x - reach).floor().max(0.0) as usize;
    let x1 = ((st.x + reach).ceil() as usize).min(acc.len());
    for (x, dst) in acc.iter_mut().enumerate().take(x1).skip(x0) {
        let dx = x as f32 + 0.5 - st.x;
        let mut v = exp_neg((dx * dx + dy * dy) * inv);
        if glint > 0.0 {
            let arm = |along: f32, across: f32| {
                let k = (1.0 - along.abs() / glint).max(0.0);
                let q = across / 0.42;
                0.55 * k * k * exp_neg(q * q)
            };
            v += arm(dx, dy) + arm(dy, dx);
        }
        let a = (st.lum * v * 1.25).min(1.0);
        if a > 0.002 {
            *dst = mix(*dst, st.color, a);
        }
    }
}

/// Diamond-glint arm length (px) of the brightest backdrop stars at screen height `h`.
fn glint_len(h: u32) -> f32 {
    (3.6 * (h as f32 / 1080.0).sqrt()).max(2.5)
}

/// Star count for screen `w × h`: `base` at 1080p and below, scaling with `√area` (stars) or the
/// area (fine dust) above, so a 4K sky gains detail instead of getting sparser.
fn star_count(base: u32, w: u32, h: u32, by_area: bool) -> u32 {
    let ratio = (f64::from(w) * f64::from(h) / (1920.0 * 1080.0)).max(1.0);
    (f64::from(base) * if by_area { ratio } else { ratio.sqrt() }) as u32
}

/// A baked backdrop star (also the anchor of a twinkle sprite).
#[derive(Clone, Copy, Debug)]
struct BgStar {
    x: f32,
    y: f32,
    lum: f32,
    color: Rgb,
}

const STAR_TINTS: [u32; 4] = [0xe6eeff, 0xfffaf0, 0xc4d8ff, 0xffe8cc];

/// Twinkle sprite for `star` at the scene clock `t` (`None` while it rests).
fn twinkle(star: &BgStar, i: u32, t: f32, s: f32, color: Rgb) -> Option<Sprite> {
    let rate = 1.6 + 2.2 * rnd(i, 71);
    let v = (t * rate + TAU * rnd(i, 72)).sin().max(0.0).powi(4);
    (v > 0.02).then(|| {
        // A pinpoint core with hair-thin glint spikes (sizes grow only with √scale: crisp at 4K).
        let k = s.sqrt();
        Sprite::Glow(Glow { c: [star.x, star.y], r: (0.75 * k).max(0.6), color, alpha: 0.8 * v, flare: (5.0 * k).max(3.0), spike: (0.38 * k).max(0.4) })
    })
}

// ---------------------------------------------------------------------------
// Scene A: Midnight Rain
// ---------------------------------------------------------------------------

const RAIN_SKY: [(f32, u32); 3] = [(0.0, 0x070a18), (0.5, 0x101730), (1.0, 0x191d38)];
/// Signature neon bokeh: warm amber, city cyan, sakura rose, violet.
const RAIN_BOKEH: [u32; 4] = [0xffb86c, 0x38bdf8, 0xff6b9d, 0xa78bfa];
const RAIN_BOKEH_COUNT: u32 = 22;
/// Rain slant from vertical (≈ 11°).
const RAIN_SLANT: f32 = 0.192;
/// `(drops, length / h, half-width px @1080p, opacity, fall speed in h per clock unit, colour)`.
const RAIN_LAYERS: [(u32, f32, f32, f32, f32, u32); 3] = [
    (50, 0.030, 0.50, 0.17, 1.6, 0x8ca0c8),
    (40, 0.055, 0.75, 0.30, 2.2, 0xb9d7f5),
    (20, 0.100, 1.15, 0.50, 2.9, 0xe1f0ff),
];
const RIPPLES: u32 = 14;
/// Wet reflection band: bottom 14 % of the screen.
const RAIN_REFLECT_Y: f32 = 0.86;

#[derive(Clone, Copy, Debug)]
struct Bokeh {
    x: f32,
    y: f32,
    r: f32,
    color: Rgb,
    lum: f32,
}

/// Bokeh palette of a theme (four colours).
fn rain_palette(color: LiveColor, accent: [u8; 3], hue: &Option<[[f32; 3]; 3]>) -> [Rgb; 4] {
    let sig = RAIN_BOKEH.map(hex);
    if let Some(t) = theme_tones(color, accent) {
        return [t.glow, t.core, t.second, mix(t.glow, t.second, 0.5)];
    }
    sig.map(|c| hue_rot(c, hue))
}

pub struct MidnightRainEngine {
    core: SceneCore,
}

impl Default for MidnightRainEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl MidnightRainEngine {
    pub fn new() -> Self {
        Self { core: SceneCore::new() }
    }

    pub fn set_color(&mut self, color: LiveColor, accent: [u8; 3]) {
        self.core.color = color;
        self.core.accent = accent;
    }

    fn bokeh(w: u32, h: u32, pal: &[Rgb; 4]) -> Vec<Bokeh> {
        let (wf, hf) = (w as f32, h as f32);
        (0..RAIN_BOKEH_COUNT)
            .map(|i| {
                // Clustered towards the horizon (y 48 %..92 %), sizes mixed.
                let y = 0.48 + 0.44 * rnd(i, 2).powf(0.8);
                Bokeh {
                    x: (0.02 + 0.96 * (i as f32 + rnd(i, 1)) / RAIN_BOKEH_COUNT as f32) * wf,
                    y: y * hf,
                    r: (0.012 + 0.034 * rnd(i, 3).powi(2)) * hf,
                    color: pal[(hash32(i ^ 0xb0c) % 4) as usize],
                    lum: 0.30 + 0.40 * rnd(i, 4),
                }
            })
            .collect()
    }

    fn backdrop_row(y: usize, acc: &mut [Rgb], w: u32, h: u32, bokeh: &[Bokeh], sky: &[(f32, Rgb)]) {
        let (wf, hf) = (w as f32, h as f32);
        let yf = y as f32 / hf;
        let base = gradient(sky, yf);
        acc.fill(base);
        let py = y as f32 + 0.5;
        // Soft city haze behind the lights (their mean colour).
        let haze = 0.05 * exp_neg(((yf - 0.76) / 0.16).powi(2));
        if haze > 0.002 && !bokeh.is_empty() {
            let mean = bokeh.iter().fold([0.0; 3], |a, b| [a[0] + b.color[0], a[1] + b.color[1], a[2] + b.color[2]]);
            let c = palette::scale(mean, haze / bokeh.len() as f32);
            for p in acc.iter_mut() {
                *p = screen(*p, c);
            }
        }
        for b in bokeh {
            let reach = b.r * 2.2;
            if (py - b.y).abs() > reach {
                continue;
            }
            let (xa, xb) = (((b.x - reach).floor().max(0.0)) as usize, ((b.x + reach).ceil().min(wf - 1.0)) as usize);
            let dy = py - b.y;
            for (x, dst) in acc.iter_mut().enumerate().take(xb + 1).skip(xa) {
                let dx = x as f32 + 0.5 - b.x;
                let d = (dx * dx + dy * dy).sqrt() / b.r;
                // Lens bokeh: luminous filled disc, gently brighter rim, soft feathered edge,
                // faint outer glow.
                let feather = (2.5 / b.r).max(0.07);
                let body = (0.62 + 0.26 * smoothstep(0.6, 0.95, d)) * (1.0 - smoothstep(1.0 - feather, 1.0 + feather, d));
                let halo = 0.12 * exp_neg((d - 1.0).max(0.0) * 3.0);
                let v = (body + halo) * b.lum;
                if v > 0.001 {
                    *dst = screen(*dst, palette::scale(b.color, v));
                }
            }
        }
        // Wet street reflection: darker band, vertical smears of the lights, a cool sheen line.
        if yf >= RAIN_REFLECT_Y {
            let depth = (yf - RAIN_REFLECT_Y) / (1.0 - RAIN_REFLECT_Y);
            let sheen = 0.05 * exp_neg(((yf - RAIN_REFLECT_Y - 0.004) / 0.004).powi(2));
            let wobble = 0.65 + 0.35 * (y as f32 * 0.9 * 1080.0 / hf).sin();
            for (x, p) in acc.iter_mut().enumerate() {
                *p = palette::scale(*p, 0.80 + 0.08 * depth);
                *p = screen(*p, palette::scale([150.0, 190.0, 255.0], sheen));
                for b in bokeh {
                    let dx = (x as f32 + 0.5 - b.x) / (b.r * 0.65);
                    if dx.abs() < 3.0 {
                        let v = 0.16 * b.lum * exp_neg(dx * dx) * wobble * (1.0 - 0.6 * depth);
                        *p = screen(*p, palette::scale(b.color, v));
                    }
                }
            }
        }
    }

    fn sprites(&self, w: u32, h: u32, phase: f32, pal: &[Rgb; 4]) -> Vec<Sprite> {
        let (wf, hf) = (w as f32, h as f32);
        let s = hf / 1080.0;
        let t = f64::from(phase);
        let tones = theme_tones(self.core.color, self.core.accent);
        let hue = sprite_hue(self.core.color, phase);
        let tint = |c: Rgb| match &tones {
            Some(tn) => mix(c, tn.core, 0.35),
            None => hue_rot(c, &hue).map(|v| v.max(0.0)),
        };
        let mut out = Vec::with_capacity(160);
        let (sl, cl) = (RAIN_SLANT, (1.0 - RAIN_SLANT * RAIN_SLANT).sqrt());
        let pad = 0.06 * hf;
        let span_x = wf + 2.0 * pad;
        let mut id = 0u32;
        for (layer, &(n, len_f, hw, alpha, speed, col)) in RAIN_LAYERS.iter().enumerate() {
            let len = len_f * hf;
            let margin = len / hf + 0.02;
            let color = tint(hex(col));
            for _ in 0..n {
                let i = id;
                id += 1;
                let v = f64::from(speed * (0.85 + 0.3 * rnd(i, 11))) / f64::from(1.0 + 2.0 * margin);
                let p = f64::from(rnd(i, 12)) + t * v;
                let cycle = p.floor() as u32;
                let fy = (p - p.floor()) as f32;
                let y_head = (fy * (1.0 + 2.0 * margin) - margin) * hf;
                let x0 = rnd(i ^ cycle.wrapping_mul(0x9e37), 13) * span_x;
                let x_head = (x0 + y_head * sl / cl).rem_euclid(span_x) - pad;
                let head = [x_head, y_head];
                let tail = [x_head - sl * len, y_head - cl * len];
                // Width grows only with √scale: razor-crisp 1–3 px streaks at 4K.
                let hw1 = (hw * s.sqrt()).max(0.5);
                let glint = if layer == 2 { mix(color, pal[(i % 4) as usize], 0.45) } else { color };
                out.push(Sprite::line(
                    tail,
                    head,
                    hw1 * 0.4,
                    hw1,
                    color,
                    glint,
                    0.0,
                    alpha,
                    1.4,
                    false,
                ));
                if layer == 2 {
                    out.push(Sprite::Glow(Glow { c: head, r: (1.1 * s.sqrt()).max(0.9), color: mix(glint, [255.0; 3], 0.4), alpha: 0.45, flare: 0.0, spike: 0.0 }));
                }
            }
        }
        // Ripples where drops land in the reflection band.
        let ring_col = tint([170.0, 200.0, 240.0]);
        for j in 0..RIPPLES {
            let p = f64::from(rnd(j, 21)) + t * f64::from(0.8 + 0.35 * rnd(j, 22));
            let cycle = p.floor() as u32;
            let life = (p - p.floor()) as f32;
            let k = j ^ cycle.wrapping_mul(0x85eb);
            let c = [(0.03 + 0.94 * rnd(k, 23)) * wf, (0.85 + 0.13 * rnd(k, 24)) * hf];
            let rmax = (0.018 + 0.02 * rnd(k, 25)) * wf.min(hf * 1.78);
            let rx = rmax * (0.12 + 0.88 * life);
            let a = 0.32 * (1.0 - life).powf(1.6) * smoothstep(0.0, 0.06, life);
            if a < 0.01 {
                continue;
            }
            let hw = (0.65 * s.sqrt()).max(0.45);
            out.push(Sprite::Ring(Ring { c, rx, ry: rx * 0.24, hw, color: ring_col, alpha: a }));
            out.push(Sprite::Ring(Ring { c, rx: rx * 0.6, ry: rx * 0.6 * 0.24, hw, color: ring_col, alpha: a * 0.55 }));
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
            let bg_pal = rain_palette(key.color, key.accent, &step_hue(key.color, key.hue_step));
            let bokeh = Self::bokeh(w, h, &bg_pal);
            let tones = theme_tones(key.color, key.accent);
            let sky: Vec<(f32, Rgb)> = RAIN_SKY.iter().map(|&(p, c)| (p, tones.map_or(hex(c), |tn| mix(hex(c), with_luma(tn.glow, luma(hex(c))), 0.25)))).collect();
            self.core.ensure_backdrop(key, &|y, acc| Self::backdrop_row(y, acc, w, h, &bokeh, &sky));
        }
        let pal = rain_palette(self.core.color, self.core.accent, &sprite_hue(self.core.color, phase));
        let sprites = self.sprites(w, h, phase, &pal);
        self.core.render(dst, w, h, &sprites, incremental)
    }
}

// ---------------------------------------------------------------------------
// Scene B: Sakura Night
// ---------------------------------------------------------------------------

const SAKURA_SKY: [(f32, u32); 3] = [(0.0, 0x070816), (0.5, 0x13112b), (1.0, 0x22183a)];
const MOON_X: f32 = 0.76;
const MOON_Y: f32 = 0.22;
const MOON_R: f32 = 0.052;
const SAKURA_STARS: u32 = 110;
const SAKURA_TWINKLES: u32 = 14;
/// `(petals, length / h, fall speed in h per clock unit, opacity)`: distant specks, mid, foreground.
const PETAL_LAYERS: [(u32, f32, f32, f32); 3] = [(18, 0.008, 0.085, 0.55), (22, 0.021, 0.13, 0.82), (16, 0.042, 0.185, 0.97)];

/// Petal colours of a theme: `(mid base, foreground base, light, pearl, vein)`.
fn petal_colors(color: LiveColor, accent: [u8; 3], hue: &Option<[[f32; 3]; 3]>) -> [Rgb; 5] {
    let h = |cs: [u32; 5]| cs.map(hex);
    match color {
        LiveColor::Borealis => h([0x6ef0d2, 0x8ff5dc, 0xc0fff0, 0xecfffa, 0x1fa896]),
        LiveColor::Crimson => h([0xff4d6d, 0xff8fa3, 0xffb3c1, 0xffe0e6, 0xa8203c]),
        LiveColor::Gold => h([0xffc94a, 0xffd166, 0xffe6a0, 0xfff8dc, 0xc8821e]),
        LiveColor::Violet => h([0xb565f5, 0xc77dff, 0xe0beff, 0xf5ebff, 0x7a36be]),
        LiveColor::Emerald => h([0x4cc97a, 0x6ee08e, 0xaaf5be, 0xe6ffec, 0x1e7a44]),
        LiveColor::Accent => {
            let t = palette::tones(color, accent, 0.0).expect("accent tones");
            [t.glow, mix(t.glow, t.core, 0.4), t.core, mix(t.core, [255.0; 3], 0.7), palette::scale(t.glow, 0.55)]
        }
        LiveColor::Default | LiveColor::HueShift => h([0xff9ec7, 0xffb8d8, 0xffd6e8, 0xfff0f6, 0xd95b96]).map(|c| hue_rot(c, hue)),
    }
}

pub struct SakuraNightEngine {
    core: SceneCore,
    stars: Vec<BgStar>,
    stars_for: (u32, u32),
}

impl Default for SakuraNightEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl SakuraNightEngine {
    pub fn new() -> Self {
        Self { core: SceneCore::new(), stars: Vec::new(), stars_for: (0, 0) }
    }

    pub fn set_color(&mut self, color: LiveColor, accent: [u8; 3]) {
        self.core.color = color;
        self.core.accent = accent;
    }

    fn make_stars(w: u32, h: u32) -> Vec<BgStar> {
        let (wf, hf) = (w as f32, h as f32);
        let (mx, my, mr) = (MOON_X * wf, MOON_Y * hf, MOON_R * hf);
        let n = star_count(SAKURA_STARS, w, h, false);
        let mut out = Vec::with_capacity(n as usize);
        let mut i = 0u32;
        while out.len() < n as usize && i < n * 4 {
            let (x, y) = (rnd(i, 31) * (wf - 2.0) + 1.0, (0.02 + 0.68 * rnd(i, 32)) * hf);
            let dm = ((x - mx).powi(2) + (y - my).powi(2)).sqrt() / mr;
            if dm > 2.8 {
                let lum = (0.22 + 0.7 * rnd(i, 33).powf(2.0)) * (1.0 - 0.5 * smoothstep(0.4, 0.72, y / hf)) * smoothstep(2.8, 6.0, dm).max(0.45);
                out.push(BgStar { x, y, lum, color: hex(STAR_TINTS[(hash32(i) % 4) as usize]) });
            }
            i += 1;
        }
        // Brightest first: the twinkles use the head of the list.
        out.sort_by(|a, b| b.lum.total_cmp(&a.lum));
        out
    }

    fn backdrop_row(y: usize, acc: &mut [Rgb], w: u32, h: u32, stars: &[BgStar], sky: &[(f32, Rgb)], halo: &[Rgb; 3]) {
        let (wf, hf) = (w as f32, h as f32);
        let yf = y as f32 / hf;
        let mut base = gradient(sky, yf);
        // Low plum horizon glow.
        base = screen(base, palette::scale([70.0, 34.0, 84.0], 0.22 * exp_neg((1.0 - yf) / 0.12)));
        acc.fill(base);
        let (mx, my, mr) = (MOON_X * wf, MOON_Y * hf, MOON_R * hf);
        let py = y as f32 + 0.5;
        let reach = mr * 10.0;
        if (py - my).abs() < reach {
            let dy = py - my;
            let (xa, xb) = ((mx - reach).max(0.0) as usize, ((mx + reach).ceil() as usize).min(w as usize));
            for (x, dst) in acc.iter_mut().enumerate().take(xb).skip(xa) {
                let dx = x as f32 + 0.5 - mx;
                let d = (dx * dx + dy * dy).sqrt() / mr;
                let e = (d - 1.0).max(0.0);
                // Layered atmospheric halo: tight silver, mid lavender, wide faint violet.
                let hv = [0.36 * exp_neg(e / 0.22), 0.17 * exp_neg(e / 0.9), 0.07 * exp_neg(e / 3.0)];
                let mut p = *dst;
                for k in 0..3 {
                    p = screen(p, palette::scale(halo[k], hv[k]));
                }
                if d < 1.0 + 2.0 / mr {
                    // Moon disc: limb darkening + soft maria, anti-aliased rim.
                    let cov = ((1.0 - d) * mr + 0.5).clamp(0.0, 1.0);
                    let mu = (1.0 - (d * d).min(1.0)).sqrt();
                    let maria = value_noise(dx / mr * 1.6 + 7.0, dy / mr * 1.6 + 3.0, 5) * 0.75 + value_noise(dx / mr * 3.2, dy / mr * 3.2, 6) * 0.25;
                    let lum = (0.84 + 0.16 * mu) * (1.0 - 0.08 * smoothstep(0.4, 0.8, maria));
                    p = mix(p, palette::scale([248.0, 244.0, 255.0], lum), cov);
                }
                *dst = p;
            }
        }
        let glint = glint_len(h);
        for (i, st) in stars.iter().enumerate() {
            if (st.y - py).abs() < glint + 1.5 {
                paint_star(acc, y, st, if i < 8 { glint } else { 0.0 });
            }
        }
    }

    fn sprites(&self, w: u32, h: u32, phase: f32) -> Vec<Sprite> {
        let (wf, hf) = (w as f32, h as f32);
        let s = hf / 1080.0;
        let t = f64::from(phase);
        let tf = phase;
        let hue = sprite_hue(self.core.color, phase);
        let [mid, fore, light, pearl, vein] = petal_colors(self.core.color, self.core.accent, &hue);
        let mut out = Vec::with_capacity(80);
        let tw_col = mix([255.0; 3], light, 0.2);
        for (i, st) in self.stars.iter().take(SAKURA_TWINKLES as usize).enumerate() {
            if let Some(sp) = twinkle(st, i as u32 + 500, tf, s, tw_col) {
                out.push(sp);
            }
        }
        let pad = 0.08 * hf;
        let span_x = wf + 2.0 * pad;
        let mut id = 0u32;
        for (layer, &(n, len_f, vy, alpha)) in PETAL_LAYERS.iter().enumerate() {
            let len = (len_f * hf).max(3.0);
            let margin = len / hf + 0.03;
            for _ in 0..n {
                let i = id;
                id += 1;
                // 70 % drift with the breeze to the right, the rest against it.
                let dir = if rnd(i, 40) < 0.7 { 1.0 } else { -1.0 };
                let v = f64::from(vy * (0.8 + 0.4 * rnd(i, 41))) / f64::from(1.0 + 2.0 * margin);
                let p = f64::from(rnd(i, 42)) + t * v;
                let cycle = p.floor() as u32;
                let fy = (p - p.floor()) as f32;
                let y = (fy * (1.0 + 2.0 * margin) - margin) * hf;
                let ph = TAU * rnd(i, 43);
                let sway = 0.03 * hf * (tf * (0.9 + 0.6 * rnd(i, 44)) + ph).sin();
                let flutter = 0.012 * hf * (tf * (2.1 + rnd(i, 45)) + ph * 1.7).sin();
                let x0 = rnd(i ^ cycle.wrapping_mul(0x2f6b), 46) * span_x;
                let x = (x0 + dir * 0.85 * (y + margin * hf) + sway).rem_euclid(span_x) - pad;
                let yaw = TAU * rnd(i, 47) + tf * (0.8 + 1.2 * rnd(i, 48));
                let pitch = TAU * rnd(i, 49) + tf * (1.0 + 1.6 * rnd(i, 50));
                let roll = TAU * rnd(i, 51) + dir * tf * (0.3 + 0.6 * rnd(i, 52));
                let (base, vein_k, lt) = match layer {
                    0 => (mix(mid, pearl, 0.5), 0.0, mix(light, pearl, 0.5)),
                    1 => (mid, 0.18, light),
                    _ => (fore, 0.38, light),
                };
                out.push(Sprite::Petal(Petal {
                    c: [x, y + flutter],
                    len,
                    roll: roll.sin_cos(),
                    fu: yaw.cos(),
                    fv: pitch.cos(),
                    base,
                    light: lt,
                    pearl,
                    vein,
                    vein_k,
                    alpha,
                }));
            }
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
        if self.stars_for != (w, h) {
            self.stars = Self::make_stars(w, h);
            self.stars_for = (w, h);
        }
        let key = self.core.key_for(w, h, phase);
        if !self.core.has_backdrop(key) {
            let bh = step_hue(key.color, key.hue_step);
            let tones = theme_tones(key.color, key.accent);
            let halo = [[215.0, 210.0, 255.0], [170.0, 160.0, 240.0], [120.0, 100.0, 200.0]].map(|c| match &tones {
                Some(tn) => mix(c, with_luma(tn.core, luma(c)), 0.28),
                None => hue_rot(c, &bh),
            });
            let sky: Vec<(f32, Rgb)> = SAKURA_SKY.iter().map(|&(p, c)| (p, hex(c))).collect();
            let stars = &self.stars;
            self.core.ensure_backdrop(key, &|y, acc| Self::backdrop_row(y, acc, w, h, stars, &sky, &halo));
        }
        let sprites = self.sprites(w, h, phase);
        self.core.render(dst, w, h, &sprites, incremental)
    }
}

// ---------------------------------------------------------------------------
// Scene C: Twilight Comets
// ---------------------------------------------------------------------------

const DUSK_SKY: [(f32, u32); 5] = [(0.0, 0x05091a), (0.35, 0x111c42), (0.62, 0x3b1d5a), (0.82, 0x6e2b62), (1.0, 0x8a3b58)];
const DUSK_STARS: u32 = 180;
const DUST_STARS: u32 = 240;
const DUSK_TWINKLES: u32 = 28;
/// Comet glide angle below the horizontal (≈ 24°).
const COMET_ANGLE: f32 = 24.0 * PI / 180.0;
/// `(cycle period in clock units, visible share of the cycle, tail length / w, size)`.
const COMETS: [(f32, f32, f32, f32); 2] = [(15.0, 1.0, 0.26, 1.0), (21.0, 0.62, 0.17, 0.72)];
/// `(period in clock units, visible share)` of the quick shooting stars.
const SHOOTING: [(f32, f32); 2] = [(2.6, 0.14), (3.7, 0.12)];

/// Comet colours: `(mist end, mist head, core end, core head, halo, nucleus)`.
fn comet_colors(color: LiveColor, accent: [u8; 3], hue: &Option<[[f32; 3]; 3]>) -> [Rgb; 6] {
    match theme_tones(color, accent) {
        Some(t) => [t.second, mix(t.glow, t.second, 0.5), t.glow, mix(t.core, [255.0; 3], 0.4), t.core, [255.0, 250.0, 238.0]],
        None => [hex(0xff7ac6), [130.0, 120.0, 255.0], [80.0, 150.0, 255.0], hex(0xa8f0ff), [150.0, 230.0, 255.0], [255.0, 246.0, 222.0]]
            .map(|c| hue_rot(c, hue)),
    }
}

pub struct TwilightCometsEngine {
    core: SceneCore,
    stars: Vec<BgStar>,
    dust: Vec<BgStar>,
    stars_for: (u32, u32),
}

impl Default for TwilightCometsEngine {
    fn default() -> Self {
        Self::new()
    }
}

/// Signed distance (in h units) from the Milky Way's diagonal axis, lower-left → upper-right.
fn milky_way_d(xn: f32, yn: f32, aspect: f32) -> f32 {
    // Axis through (0.05·w, 0.80·h) and (0.95·w, 0.04·h), measured in h units.
    let (ax, ay, bx, by) = (0.05 * aspect, 0.80, 0.95 * aspect, 0.04);
    let (dx, dy) = (bx - ax, by - ay);
    let l = (dx * dx + dy * dy).sqrt();
    ((xn * aspect - ax) * dy - (yn - ay) * dx) / l
}

impl TwilightCometsEngine {
    pub fn new() -> Self {
        Self { core: SceneCore::new(), stars: Vec::new(), dust: Vec::new(), stars_for: (0, 0) }
    }

    pub fn set_color(&mut self, color: LiveColor, accent: [u8; 3]) {
        self.core.color = color;
        self.core.accent = accent;
    }

    fn make_stars(w: u32, h: u32) -> (Vec<BgStar>, Vec<BgStar>) {
        let (wf, hf) = (w as f32, h as f32);
        let mut stars: Vec<BgStar> = (0..star_count(DUSK_STARS, w, h, false))
            .map(|i| {
                let y = (0.01 + 0.71 * rnd(i, 61).powf(1.25)) * hf;
                let lum = (0.2 + 0.78 * rnd(i, 62).powf(2.4)) * (1.0 - 0.7 * smoothstep(0.42, 0.74, y / hf));
                BgStar { x: rnd(i, 60) * (wf - 2.0) + 1.0, y, lum, color: hex(STAR_TINTS[(hash32(i ^ 7) % 4) as usize]) }
            })
            .collect();
        stars.sort_by(|a, b| b.lum.total_cmp(&a.lum));
        // Faint stardust crowding the Milky Way band.
        let aspect = wf / hf;
        let dust = (0..star_count(DUST_STARS, w, h, true))
            .filter_map(|i| {
                let along = rnd(i, 64);
                let (ax, ay, bx, by) = (0.05 * aspect, 0.80, 0.95 * aspect, 0.04);
                let (dx, dy) = (bx - ax, by - ay);
                let l = (dx * dx + dy * dy).sqrt();
                let off = (rnd(i, 65) + rnd(i, 66) + rnd(i, 67) - 1.5) * 0.09;
                let xn = (ax + dx * along - dy / l * off) / aspect;
                let yn = ay + dy * along + dx / l * off;
                ((0.0..1.0).contains(&xn) && (0.0..0.78).contains(&yn)).then(|| BgStar {
                    x: xn * wf,
                    y: yn * hf,
                    lum: 0.12 + 0.28 * rnd(i, 68),
                    color: hex(STAR_TINTS[(hash32(i ^ 9) % 4) as usize]),
                })
            })
            .collect();
        (stars, dust)
    }

    #[allow(clippy::too_many_arguments)]
    fn backdrop_row(y: usize, acc: &mut [Rgb], w: u32, h: u32, stars: &[BgStar], dust: &[BgStar], sky: &[(f32, Rgb)], veil: &[Rgb; 2]) {
        let (wf, hf) = (w as f32, h as f32);
        let yn = y as f32 / hf;
        acc.fill(gradient(sky, yn));
        let aspect = wf / hf;
        let fade = 1.0 - smoothstep(0.55, 0.84, yn);
        if fade > 0.0 {
            for (x, p) in acc.iter_mut().enumerate() {
                let xn = (x as f32 + 0.5) / wf;
                let d = milky_way_d(xn, yn, aspect);
                if d.abs() > 0.30 {
                    continue;
                }
                let band = exp_neg((d / 0.11).powi(2));
                if band < 0.01 {
                    continue;
                }
                let (u, v) = (xn * aspect, yn);
                // Multi-scale stardust: clouds, clumps and a fine grain (≈ 12 px cells at 1080p).
                let n = 0.5 * value_noise(u * 12.0, v * 12.0, 81) + 0.3 * value_noise(u * 31.0, v * 31.0, 82) + 0.2 * value_noise(u * 90.0, v * 90.0, 85);
                let lane = 1.0 - 0.45 * exp_neg((d / 0.022).powi(2)) * value_noise(u * 7.0, v * 7.0, 83);
                let k = band * (0.30 + 0.70 * n) * lane * fade * 0.12;
                let c = mix(veil[0], veil[1], value_noise(u * 4.0, v * 4.0, 84));
                *p = screen(*p, palette::scale(c, k));
            }
        }
        let py = y as f32 + 0.5;
        let glint = glint_len(h);
        for (i, st) in stars.iter().chain(dust).enumerate() {
            if (st.y - py).abs() < glint + 1.5 {
                paint_star(acc, y, st, if i < 12 { glint } else { 0.0 });
            }
        }
    }

    fn sprites(&self, w: u32, h: u32, phase: f32) -> Vec<Sprite> {
        let (wf, hf) = (w as f32, h as f32);
        let s = hf / 1080.0;
        let tf = phase;
        let hue = sprite_hue(self.core.color, phase);
        let [mist_end, mist_head, core_end, core_head, halo, nucleus] = comet_colors(self.core.color, self.core.accent, &hue);
        let mut out = Vec::with_capacity(96);
        for (i, st) in self.stars.iter().take(DUSK_TWINKLES as usize).enumerate() {
            if let Some(sp) = twinkle(st, i as u32, tf, s, mix(st.color, core_head, 0.15)) {
                out.push(sp);
            }
        }
        let (ca, sa) = (COMET_ANGLE.cos(), COMET_ANGLE.sin());
        // Quick shooting stars (behind the comets).
        for (ci, &(period, vis)) in SHOOTING.iter().enumerate() {
            let p = f64::from(phase) / f64::from(period) + f64::from(rnd(ci as u32, 90));
            let cycle = p.floor() as u32;
            let local = (p - p.floor()) as f32;
            if local >= vis {
                continue;
            }
            let l = local / vis;
            let k = cycle.wrapping_mul(0x9e37) ^ ci as u32;
            let dir = if rnd(k, 91) < 0.5 { 1.0 } else { -1.0 };
            let ang = (22.0 + 18.0 * rnd(k, 92)).to_radians();
            let (dx, dy) = (dir * ang.cos(), ang.sin());
            let start = [(0.12 + 0.76 * rnd(k, 93)) * wf, (0.05 + 0.36 * rnd(k, 94)) * hf];
            let travel = 0.22 * wf * (1.0 - (1.0 - l).powi(2));
            let head = [start[0] + dx * travel, start[1] + dy * travel];
            let len = 0.085 * wf * (0.35 + 0.65 * l);
            let env = (PI * l).sin().powf(0.7);
            out.push(Sprite::line(
                [head[0] - dx * len, head[1] - dy * len],
                head,
                0.3,
                (0.8 * s.sqrt()).max(0.7),
                core_end,
                [235.0, 245.0, 255.0],
                0.0,
                0.9 * env,
                1.6,
                false,
            ));
            out.push(Sprite::Glow(Glow { c: head, r: (1.0 * s.sqrt()).max(0.9), color: [240.0, 248.0, 255.0], alpha: 0.85 * env, flare: 0.0, spike: 0.0 }));
        }
        // The slow, majestic comets.
        for (ci, &(period, vis, tail_f, size)) in COMETS.iter().enumerate() {
            let p = f64::from(phase) / f64::from(period) + f64::from(0.37 * ci as f32);
            let cycle = p.floor() as u32;
            let local = (p - p.floor()) as f32;
            if local >= vis {
                continue;
            }
            let q = local / vis;
            let k = cycle.wrapping_mul(0x51ed) ^ (ci as u32 * 7);
            let y0 = if ci == 0 { 0.04 + 0.12 * rnd(k, 95) } else { 0.10 + 0.18 * rnd(k, 95) };
            let (xs, xe) = (-0.06, 0.74);
            let hx = (xs + (xe - xs) * q) * wf;
            let head = [hx, y0 * hf + (hx - xs * wf) * sa / ca];
            let env = smoothstep(0.0, 0.10, q) * (1.0 - smoothstep(0.74, 1.0, q));
            if env < 0.01 {
                continue;
            }
            let tail = tail_f * wf;
            let u = [-ca, -sa];
            let at = |d: f32| [head[0] + u[0] * d, head[1] + u[1] * d];
            // Crisp detail grows only with √scale (pixel-sharp at 4K); the soft plasma with `h`.
            let ks = s.sqrt() * size;
            // Silky translucent outer plasma wake.
            out.push(Sprite::line(
                at(tail),
                at(0.004 * wf),
                0.030 * hf * size,
                0.006 * hf * size,
                mist_end,
                mist_head,
                0.0,
                0.30 * env,
                1.3,
                true,
            ));
            // Soft ion sheath around the filament.
            out.push(Sprite::line(
                at(tail * 0.72),
                head,
                0.0042 * hf * size,
                0.0016 * hf * size,
                core_end,
                core_head,
                0.0,
                0.42 * env,
                1.6,
                true,
            ));
            // Split strands fanning out of the coma (crisp hairlines, ±1–3°, rooted right at `head`
            // so they never clip/pop mid-tail).
            for (j, &(ang, len_f, alpha)) in [(-0.045f32, 0.62f32, 0.30f32), (-0.022, 0.80, 0.36), (0.018, 0.70, 0.32), (0.040, 0.48, 0.26)].iter().enumerate() {
                let (cs, sn) = (ang.cos(), ang.sin());
                let v = [u[0] * cs - u[1] * sn, u[0] * sn + u[1] * cs];
                let l = tail * len_f;
                let wob = 0.04 * (tf * 0.8 + j as f32 * 1.9).sin();
                out.push(Sprite::line(
                    [head[0] + v[0] * l, head[1] + v[1] * l * (1.0 + wob)],
                    head,
                    0.2,
                    (0.42 * ks).max(0.45),
                    mist_head,
                    mix(core_head, mist_head, 0.3),
                    0.0,
                    alpha * env,
                    1.5,
                    false,
                ));
            }
            // Razor-fine white-cyan filament at the heart of the tail.
            out.push(Sprite::line(
                at(tail * 0.66),
                head,
                0.2,
                (0.55 * ks).max(0.5),
                core_end,
                mix(core_head, [255.0; 3], 0.55),
                0.0,
                0.92 * env,
                1.7,
                false,
            ));
            // Split stardust sparks with micro-trails drifting back from the head.
            for j in 0..14u32 {
                let drift = (tf * 0.55 + rnd(j, 96 + ci as u32)).fract();
                let back = (0.014 + 0.011 * j as f32 + 0.05 * drift) * wf * size;
                let side = ((rnd(j, 97) - 0.5) * 0.026 + 0.006 * (tf * 1.7 + j as f32).sin()) * hf * size;
                let c = [head[0] + u[0] * back - u[1] * side, head[1] + u[1] * back + u[0] * side];
                let a = env * (1.0 - drift) * (1.0 - j as f32 / 18.0);
                if a > 0.02 {
                    let col = mix(core_head, [255.0; 3], 0.55);
                    let trail = (5.0 + 9.0 * rnd(j, 98)) * ks;
                    out.push(Sprite::line(
                        [c[0] + u[0] * trail, c[1] + u[1] * trail],
                        c,
                        0.15,
                        (0.38 * ks).max(0.4),
                        core_end,
                        col,
                        0.0,
                        0.6 * a,
                        1.2,
                        false,
                    ));
                    out.push(Sprite::Glow(Glow {
                        c,
                        r: (0.6 * ks).max(0.5),
                        color: col,
                        alpha: a,
                        flare: if j % 3 == 0 { (4.5 * ks).max(2.5) } else { 0.0 },
                        spike: (0.36 * ks).max(0.4),
                    }));
                }
            }
            // Coma: a wide faint violet bloom, a cyan halo, a tight corona, then the white-hot
            // pinpoint nucleus with needle diffraction spikes.
            out.push(Sprite::Glow(Glow { c: head, r: 0.020 * hf * size, color: mist_head, alpha: 0.24 * env, flare: 0.0, spike: 0.0 }));
            out.push(Sprite::Glow(Glow { c: head, r: 0.0085 * hf * size, color: halo, alpha: 0.45 * env, flare: 0.0, spike: 0.0 }));
            out.push(Sprite::Glow(Glow { c: head, r: (3.0 * ks).max(1.4), color: mix(halo, nucleus, 0.5), alpha: 0.8 * env, flare: 0.0, spike: 0.0 }));
            out.push(Sprite::Glow(Glow {
                c: head,
                r: (1.3 * ks).max(0.9),
                color: mix(nucleus, [255.0; 3], 0.6),
                alpha: env,
                flare: 0.06 * hf * size,
                spike: (0.5 * ks).max(0.45),
            }));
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
        if self.stars_for != (w, h) {
            (self.stars, self.dust) = Self::make_stars(w, h);
            self.stars_for = (w, h);
        }
        let key = self.core.key_for(w, h, phase);
        if !self.core.has_backdrop(key) {
            let bh = step_hue(key.color, key.hue_step);
            let tones = theme_tones(key.color, key.accent);
            // The dusk bands (from the violet one down) take the theme; the zenith stays deep blue.
            let sky: Vec<(f32, Rgb)> = DUSK_SKY
                .iter()
                .map(|&(p, c)| {
                    let c = hex(c);
                    let c = if p >= 0.6 {
                        match &tones {
                            Some(tn) => mix(c, with_luma(mix(tn.glow, tn.second, 0.4), luma(c)), 0.55),
                            None => hue_rot(c, &bh),
                        }
                    } else {
                        c
                    };
                    (p, c)
                })
                .collect();
            let veil = [[120.0, 132.0, 195.0], [176.0, 126.0, 196.0]].map(|c| match &tones {
                Some(tn) => mix(c, tn.core, 0.3),
                None => hue_rot(c, &bh),
            });
            let (stars, dust) = (&self.stars, &self.dust);
            self.core.ensure_backdrop(key, &|y, acc| Self::backdrop_row(y, acc, w, h, stars, dust, &sky, &veil));
        }
        let sprites = self.sprites(w, h, phase);
        self.core.render(dst, w, h, &sprites, incremental)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::super::{coalesce_present_strips, MAX_PRESENT_STRIPS};
    use super::*;

    trait AnimeScene {
        fn set(&mut self, c: LiveColor, a: [u8; 3]);
        fn frame(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32, inc: bool) -> LiveDirty;
    }
    macro_rules! scene {
        ($t:ty) => {
            impl AnimeScene for $t {
                fn set(&mut self, c: LiveColor, a: [u8; 3]) {
                    self.set_color(c, a);
                }
                fn frame(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32, inc: bool) -> LiveDirty {
                    self.render_bgra_dirty(dst, w, h, phase, inc)
                }
            }
        };
    }
    scene!(MidnightRainEngine);
    scene!(SakuraNightEngine);
    scene!(TwilightCometsEngine);

    fn make(kind: usize) -> Box<dyn AnimeScene> {
        match kind {
            0 => Box::new(MidnightRainEngine::new()),
            1 => Box::new(SakuraNightEngine::new()),
            _ => Box::new(TwilightCometsEngine::new()),
        }
    }

    const NAMES: [&str; 3] = ["midnight-rain", "sakura-night", "twilight-comets"];

    fn full(kind: usize, color: LiveColor, w: u32, h: u32, phase: f32) -> Vec<u8> {
        let mut e = make(kind);
        e.set(color, [0, 120, 215]);
        let mut buf = vec![0u8; (w * h * 4) as usize];
        assert_eq!(e.frame(&mut buf, w, h, phase, false), LiveDirty::Full);
        buf
    }

    #[test]
    fn incremental_frames_match_full_frames_pixel_for_pixel() {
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
                for step in 0..24 {
                    // 60 FPS steps plus a few big jumps (wraps, new cycles).
                    phase += if step % 7 == 6 { 5.3 } else { 0.0075 };
                    let before = a.clone();
                    let dirty = eng.frame(&mut a, w, h, phase, true);
                    let want = full(kind, color, w, h, phase);
                    assert!(a == want, "{name} {color:?}: incremental differs from full at {phase}");
                    let LiveDirty::Rects(rects) = dirty else {
                        // The hue-shift backdrop steps every 10°: a full frame then.
                        assert_eq!(color, LiveColor::HueShift, "{name}: {dirty:?}");
                        continue;
                    };
                    partial += 1;
                    for (k, r) in rects.iter().enumerate() {
                        assert!(!r.is_empty() && r.x0 >= 0 && r.y0 >= 0 && r.x1 <= w as i32 && r.y1 <= h as i32);
                        for o in &rects[k + 1..] {
                            assert!(!r.near(o, 0), "overlap {r:?} {o:?}");
                        }
                    }
                    let strips = coalesce_present_strips(&rects, h, MAX_PRESENT_STRIPS);
                    assert!(strips.len() <= MAX_PRESENT_STRIPS);
                    let area: i64 = rects.iter().map(|r| i64::from(r.x1 - r.x0) * i64::from(r.y1 - r.y0)).sum();
                    // Rain is dense at this toy size (≈ 9 % of a 4K frame); the others stay small
                    // frame to frame (a 5-unit clock jump moves everything far: no bound then).
                    let cap = match (kind, step % 7 == 6) {
                        (_, true) => i64::from(w * h),
                        (0, _) => i64::from(w * h) * 3 / 4,
                        _ => i64::from(w * h) / 4,
                    };
                    assert!(area <= cap, "{name}: dirty area {area}");
                    // Every changed pixel lies inside a dirty rect.
                    for y in 0..h as usize {
                        let row = y * iw * 4..(y + 1) * iw * 4;
                        if a[row.clone()] == before[row] {
                            continue;
                        }
                        for x in 0..iw {
                            let o = (y * iw + x) * 4;
                            if a[o..o + 4] != before[o..o + 4] {
                                let (xi, yi) = (x as i32, y as i32);
                                assert!(rects.iter().any(|r| xi >= r.x0 && xi < r.x1 && yi >= r.y0 && yi < r.y1), "{name} pixel {x},{y}");
                            }
                        }
                    }
                }
                assert!(partial >= 12, "{name} {color:?}: mostly partial frames ({partial})");
                // Resize / non-incremental → full.
                let mut small = vec![0u8; 200 * 120 * 4];
                assert_eq!(eng.frame(&mut small, 200, 120, phase, true), LiveDirty::Full);
            }
        }
    }

    #[test]
    fn scenes_animate_and_stay_opaque() {
        let (w, h) = (480u32, 270u32);
        for (kind, &name) in NAMES.iter().enumerate() {
            let a = full(kind, LiveColor::Default, w, h, 10.0);
            let b = full(kind, LiveColor::Default, w, h, 10.2);
            assert!(a != b, "{name} animates");
            assert!(a.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
        }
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
    fn colour_themes_produce_distinct_palettes() {
        let (w, h) = (320u32, 180u32);
        for (kind, &name) in NAMES.iter().enumerate() {
            let frames: Vec<(LiveColor, Vec<u8>)> = LiveColor::ALL.iter().map(|&c| (c, full(kind, c, w, h, 4.0))).collect();
            for i in 0..frames.len() {
                for j in i + 1..frames.len() {
                    assert!(frames[i].1 != frames[j].1, "{name}: {:?} == {:?}", frames[i].0, frames[j].0);
                }
            }
            let m = |c: LiveColor| mean_rgb(&frames.iter().find(|f| f.0 == c).unwrap().1);
            let (crim, emer) = (m(LiveColor::Crimson), m(LiveColor::Emerald));
            assert!(crim[0] - crim[1] > emer[0] - emer[1], "{name}: crimson warmer than emerald");
            // Follow Accent tracks the shell accent.
            let mut e = make(kind);
            let mut x = vec![0u8; (w * h * 4) as usize];
            let mut y = x.clone();
            e.set(LiveColor::Accent, [255, 40, 40]);
            e.frame(&mut x, w, h, 4.0, false);
            e.set(LiveColor::Accent, [40, 200, 255]);
            assert_eq!(e.frame(&mut y, w, h, 4.0, true), LiveDirty::Full, "{name}: new accent rebuilds");
            assert!(x != y);
        }
    }

    #[test]
    fn backdrops_are_dark_enough_for_white_icon_labels() {
        let (w, h) = (480u32, 270u32);
        for (kind, &name) in NAMES.iter().enumerate() {
            for c in LiveColor::ALL {
                let m = mean_rgb(&full(kind, c, w, h, 2.0));
                let l = 0.2126 * m[0] + 0.7152 * m[1] + 0.0722 * m[2];
                assert!(l < 70.0, "{name} {c:?}: mean luma {l}");
            }
        }
    }

    #[test]
    fn sakura_moon_and_petals_and_comet_glow() {
        let (w, h) = (640u32, 360u32);
        let buf = full(1, LiveColor::Default, w, h, 6.0);
        let at = |b: &[u8], x: u32, y: u32| {
            let o = ((y * w + x) * 4) as usize;
            [b[o + 2], b[o + 1], b[o]]
        };
        let moon = at(&buf, (MOON_X * w as f32) as u32, (MOON_Y * h as f32) as u32);
        assert!(moon.iter().all(|&v| v > 190), "luminous moon {moon:?}");
        let pink = buf.as_chunks::<4>().0.iter().filter(|p| p[2] > 180 && i32::from(p[2]) > i32::from(p[1]) + 30 && p[0] > p[1]).count();
        assert!(pink > 40, "pink petals: {pink}");
        // The comet head is white-hot somewhere in the upper-to-mid sky.
        let c = full(2, LiveColor::Default, w, h, 4.0);
        let hot = c.as_chunks::<4>().0.iter().filter(|p| p[0] > 230 && p[1] > 230 && p[2] > 220).count();
        assert!(hot > 3, "comet nucleus: {hot}");
        // Rain: crisp bright streaks exist over the dark sky.
        let r = full(0, LiveColor::Default, w, h, 4.0);
        let streak = r.as_chunks::<4>().0.iter().take((w * h / 2) as usize).filter(|p| p[0] > 80 && p[1] > 70).count();
        assert!(streak > 20, "rain streaks: {streak}");
    }

    #[test]
    fn petal_shape_has_a_notch() {
        assert!(Petal::shape(0.5, 0.0) < 0.0, "inside the blade");
        assert!(Petal::shape(0.97, 0.0) > 0.0, "notch at the tip centre");
        assert!(Petal::shape(0.93, 0.15) < 0.0, "lobe beside the notch");
        assert!(Petal::shape(0.5, 0.4) > 0.0, "outside the side");
    }

    #[test]
    fn bayer4_is_balanced_and_smooths_shallow_ramp_without_clipping() {
        let sum: i32 = BAYER4.iter().flatten().sum();
        assert_eq!(sum, 0, "4x4 Bayer matrix must have zero DC bias");
        for y in 0..4 {
            for x in 0..4 {
                let d = dither(x, y);
                assert!((-0.5..0.5).contains(&d), "dither offset {d} out of [-0.5, +0.5)");
                assert_eq!(quantize_dither(0.0, d), 0);
                assert_eq!(quantize_dither(255.0, d), 255);
                assert_eq!(quantize_dither(16.0, d), 16);
            }
        }
        // Shallow 1-step ramp from 16.0 to 17.0 in 1/16 LSB steps: spatial mean increases monotonically
        // and stays strictly within [16, 17].
        let mut prev_sum = 0u32;
        for step in 0..=16 {
            let v = 16.0 + step as f32 / 16.0;
            let mut tile_sum = 0u32;
            for y in 0..4 {
                for x in 0..4 {
                    let q = u32::from(quantize_dither(v, dither(x, y)));
                    assert!(q == 16 || q == 17, "unexpected value {q} at step {step}");
                    tile_sum += q;
                }
            }
            assert!(tile_sum >= prev_sum, "non-monotone ramp at step {step}");
            prev_sum = tile_sum;
        }
        assert_eq!(prev_sum, 17 * 16);

        // Compositing a soft sprite over the pre-dithered backdrop preserves exact values when delta=0
        // and maintains zero mean error on a 0.5-LSB blend.
        for y in 0..4 {
            for x in 0..4 {
                let bg = quantize_dither(16.5, dither(x, y));
                let mut px = [bg, bg, bg, 255];
                store(&mut px, [f32::from(bg); 3], x as i32, y as i32);
                assert_eq!(px[0], bg, "zero-delta store must be bit-preserving");
            }
        }
        let mut sum_half = 0u32;
        for y in 0..4 {
            for x in 0..4 {
                let bg = quantize_dither(16.5, dither(x, y));
                let mut px = [bg, bg, bg, 255];
                store(&mut px, [f32::from(bg) + 0.5; 3], x as i32, y as i32);
                sum_half += u32::from(px[0]);
            }
        }
        assert_eq!(sum_half, 17 * 16);
    }

    /// Writes four 1280×720 preview PNGs into `$NFUA_LIVE_PREVIEW_DIR`.
    /// `NFUA_LIVE_PREVIEW_DIR=/tmp/previews cargo test -p nfua-desktop-rs --lib render_live_previews -- --ignored`
    #[test]
    #[ignore]
    fn render_live_previews() {
        let Ok(dir) = std::env::var("NFUA_LIVE_PREVIEW_DIR") else {
            eprintln!("set NFUA_LIVE_PREVIEW_DIR");
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (w, h) = (1280u32, 720u32);
        let save = |name: &str, bgra: &[u8]| {
            let f = std::fs::File::create(dir.join(name)).unwrap();
            let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w, h);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let rgb: Vec<u8> = bgra.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0]]).collect();
            enc.write_header().unwrap().write_image_data(&rgb).unwrap();
        };
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let mut aurora = super::super::AuroraEngine::new();
        aurora.set_color(LiveColor::Borealis, [0; 3]);
        aurora.render_bgra(&mut buf, w, h, 12.0);
        save("borealis.png", &buf);
        for (kind, name, phase) in [(0, "midnight_rain.png", 7.3f32), (1, "sakura_night.png", 9.0), (2, "twilight_comets.png", 6.2)] {
            save(name, &full(kind, LiveColor::Default, w, h, phase));
        }
    }

    /// 1080p frames plus 1000×1000 native-pixel crops of 4K renders (Northern Lights around the
    /// main curtain's lower edge, Twilight Comets around the comet head; Midnight Rain and Sakura
    /// Night crops too), written into `$NFUA_LIVE_PREVIEW_DIR`; prints release-build 4K frame times.
    /// `NFUA_LIVE_PREVIEW_DIR=/tmp/previews cargo test --release -p nfua-desktop-rs --lib render_4k_previews -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn render_4k_previews() {
        let Ok(dir) = std::env::var("NFUA_LIVE_PREVIEW_DIR") else {
            eprintln!("set NFUA_LIVE_PREVIEW_DIR");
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
        const C: u32 = 1000;
        let crop = |buf: &[u8], w: u32, h: u32, cx: u32, cy: u32| -> Vec<u8> {
            let x0 = cx.saturating_sub(C / 2).min(w - C) as usize;
            let y0 = cy.saturating_sub(C / 2).min(h - C) as usize;
            let mut out = Vec::with_capacity((C * C * 4) as usize);
            for y in y0..y0 + C as usize {
                let o = (y * w as usize + x0) * 4;
                out.extend_from_slice(&buf[o..o + C as usize * 4]);
            }
            out
        };
        let time = |f: &mut dyn FnMut(f32)| {
            let mut best = f64::MAX;
            for i in 0..20 {
                let t = std::time::Instant::now();
                f(12.0 + i as f32 * 0.016);
                best = best.min(t.elapsed().as_secs_f64() * 1000.0);
            }
            best
        };
        let (w1, h1, w4, h4) = (1920u32, 1080u32, 3840u32, 2160u32);
        let mut b1 = vec![0u8; (w1 * h1 * 4) as usize];
        let mut b4 = vec![0u8; (w4 * h4 * 4) as usize];
        let mut aurora = super::super::AuroraEngine::new();
        aurora.set_color(LiveColor::Borealis, [0; 3]);
        aurora.render_bgra(&mut b1, w1, h1, 12.0);
        save("borealis_1080p.png", &b1, w1, h1);
        aurora.render_bgra(&mut b4, w4, h4, 12.0);
        // Around the main curtain's lower edge, left of centre.
        let rim = super::super::borealis::BorealisEngine::rim_row(1, (w4 / 3) as usize, w4 as usize, h4 as usize, 12.0) as u32;
        save("borealis_4k_crop.png", &crop(&b4, w4, h4, w4 / 3, rim.saturating_sub(C / 4)), C, C);
        let full_ms = time(&mut |p| {
            let _ = aurora.render_bgra_dirty(&mut b4, w4, h4, p, false);
        });
        let inc_ms = time(&mut |p| {
            let _ = aurora.render_bgra_dirty(&mut b4, w4, h4, p, true);
        });
        eprintln!("4K northern-lights: full {full_ms:.2} ms | incremental {inc_ms:.2} ms");
        for (kind, name, phase) in [(0usize, "midnight_rain", 7.3f32), (1, "sakura_night", 9.0), (2, "twilight_comets", 6.2)] {
            save(&format!("{name}_1080p.png"), &full(kind, LiveColor::Default, w1, h1, phase), w1, h1);
            let big = full(kind, LiveColor::Default, w4, h4, phase);
            // Comets: centre on the brightest white-hot pixel (the nucleus); others: the middle.
            let (cx, cy) = if kind == 2 {
                let mut best = (0u32, 0usize);
                for (i, p) in big.as_chunks::<4>().0.iter().enumerate() {
                    let v = u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2]);
                    if v > best.0 && (i / w4 as usize) < h4 as usize * 2 / 3 {
                        best = (v, i);
                    }
                }
                ((best.1 % w4 as usize) as u32, (best.1 / w4 as usize) as u32)
            } else {
                (w4 / 2, h4 / 2)
            };
            save(&format!("{name}_4k_crop.png"), &crop(&big, w4, h4, cx, cy), C, C);
            let mut e = make(kind);
            let full_ms = time(&mut |p| {
                let _ = e.frame(&mut b4, w4, h4, p, false);
            });
            let inc_ms = time(&mut |p| {
                let _ = e.frame(&mut b4, w4, h4, p, true);
            });
            eprintln!("4K {}: full {full_ms:.2} ms | incremental {inc_ms:.2} ms", NAMES[kind]);
        }
    }

    /// 4K (3840x2160) incremental steady-state benchmark (60 frames, dt = 0.45/144) for all 3 anime
    /// scenes + PolyhedraEngine. Measures process CPU ms/frame, est. % of 16 cores @ 144 FPS, wall
    /// ms/frame, dirty pixels, and optional PSNR/MAE against reference `.raw` files in
    /// `$NFUA_LW_REF_DIR` (write with `NFUA_LW_REF_WRITE=1`).
    #[test]
    #[ignore]
    fn bench_4k_all_scenes() {
        fn cpu_ms() -> f64 {
            let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
            unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
            ts.tv_sec as f64 * 1000.0 + ts.tv_nsec as f64 / 1e6
        }
        fn psnr_mae(a: &[u8], b: &[u8]) -> (f64, f64, u8) {
            assert_eq!(a.len(), b.len());
            let mut sum_sq = 0.0f64;
            let mut sum_abs = 0.0f64;
            let mut max_err = 0u8;
            let mut count = 0u64;
            for (pa, pb) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0.iter()) {
                for ch in 0..3 {
                    let d = (i32::from(pa[ch]) - i32::from(pb[ch])).unsigned_abs() as u8;
                    if d > max_err {
                        max_err = d;
                    }
                    let df = f64::from(d);
                    sum_sq += df * df;
                    sum_abs += df;
                    count += 1;
                }
            }
            let mse = sum_sq / count as f64;
            let mae = sum_abs / count as f64;
            let psnr = if mse == 0.0 { f64::INFINITY } else { 10.0 * (255.0 * 255.0 / mse).log10() };
            (psnr, mae, max_err)
        }

        let (w, h) = (3840u32, 2160u32);
        let dt = 0.45f32 / 144.0;
        let frames = 60usize;
        let ref_dir = std::env::var("NFUA_LW_REF_DIR").ok().map(std::path::PathBuf::from);
        let write_ref = std::env::var("NFUA_LW_REF_WRITE").ok().as_deref() == Some("1");
        if let (Some(dir), true) = (&ref_dir, write_ref) {
            std::fs::create_dir_all(dir).unwrap();
        }
        let mut buf = vec![0u8; (w * h * 4) as usize];

        let mut run_scene = |name: &str, start_phase: f32, f: &mut dyn FnMut(&mut [u8], f32, bool) -> LiveDirty| {
            // Warmup: initial full frame + 3 incremental frames
            let _ = f(&mut buf, start_phase - dt * 3.0, false);
            for k in 1..=3 {
                let _ = f(&mut buf, start_phase - dt * (3 - k) as f32, true);
            }
            let mut dirty_px = 0i64;
            let mut upload_px = 0i64;
            let t0 = std::time::Instant::now();
            let c0 = cpu_ms();
            for i in 0..frames {
                let ph = start_phase + (i + 1) as f32 * dt;
                let d = f(&mut buf, ph, true);
                match d {
                    LiveDirty::Rects(r) => {
                        dirty_px += r.iter().map(|x| i64::from(x.x1 - x.x0) * i64::from(x.y1 - x.y0)).sum::<i64>();
                        upload_px += coalesce_present_strips(&r, h, MAX_PRESENT_STRIPS)
                            .iter()
                            .map(|x| i64::from(x.x1 - x.x0) * i64::from(x.y1 - x.y0))
                            .sum::<i64>();
                    }
                    LiveDirty::Band { y0, y1 } => {
                        let a = i64::from(w) * i64::from(y1.saturating_sub(y0));
                        dirty_px += a;
                        upload_px += a;
                    }
                    LiveDirty::Full => {
                        dirty_px += i64::from(w) * i64::from(h);
                        upload_px += i64::from(w) * i64::from(h);
                    }
                }
            }
            let cpu = (cpu_ms() - c0) / frames as f64;
            let wall = t0.elapsed().as_secs_f64() * 1000.0 / frames as f64;
            let pct16 = cpu * 0.9;
            let d_pct = dirty_px as f64 / frames as f64 / f64::from(w * h) * 100.0;
            let u_pct = upload_px as f64 / frames as f64 / f64::from(w * h) * 100.0;

            let mut qual = String::new();
            if let Some(dir) = &ref_dir {
                let path = dir.join(format!("{name}.raw"));
                if write_ref {
                    std::fs::write(&path, &buf).unwrap();
                    qual = " [saved ref]".into();
                } else if let Ok(ref_buf) = std::fs::read(&path) {
                    let (psnr, mae, mx) = psnr_mae(&buf, &ref_buf);
                    qual = format!(" | PSNR {psnr:.2} dB, MAE {mae:.4}/255, max_err {mx}");
                }
            }
            eprintln!(
                "{name:<22} | CPU {cpu:6.3} ms/f ({pct16:5.2}% of 16c@144) | wall {wall:6.3} ms/f | dirty {d_pct:5.2}% | upload {u_pct:5.2}%{qual}"
            );
        };

        let mut rain = MidnightRainEngine::new();
        run_scene("midnight-rain", 7.3, &mut |b, ph, inc| rain.render_bgra_dirty(b, w, h, ph, inc));

        let mut sakura = SakuraNightEngine::new();
        run_scene("sakura-night", 9.0, &mut |b, ph, inc| sakura.render_bgra_dirty(b, w, h, ph, inc));

        let mut comets = TwilightCometsEngine::new();
        run_scene("twilight-comets-2c", 2.0, &mut |b, ph, inc| comets.render_bgra_dirty(b, w, h, ph, inc));
        let mut comets1 = TwilightCometsEngine::new();
        run_scene("twilight-comets-1c", 6.2, &mut |b, ph, inc| comets1.render_bgra_dirty(b, w, h, ph, inc));

        let mut poly = super::super::PolyhedraEngine::new();
        run_scene("polyhedra-ico-star", 30.0, &mut |b, ph, inc| poly.render_bgra_dirty(b, w, h, ph, inc));
        let mut poly2 = super::super::PolyhedraEngine::new();
        run_scene("polyhedra-oct-stella", 8.0, &mut |b, ph, inc| poly2.render_bgra_dirty(b, w, h, ph, inc));
    }
}
