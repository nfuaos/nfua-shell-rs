//! Northern Lights: `aurora-silk` with `live_color = borealis`.
//!
//! Folded auroral curtains drawn the way they look in a long-exposure photograph:
//! - a deep arctic midnight sky (`#020610` → `#051120`) with ~140 pinpoint stars, baked once per
//!   resize into a dithered backdrop (no per-frame star cost);
//! - three curtains hanging along slowly undulating S-curve magnetic arcs `y_base(x, t)`. The lower
//!   edge is the brightest part of each curtain, but below the arc the light is feathered into a
//!   soft atmospheric bloom (a wide Gaussian plus a faint exponential glow), so overlapping
//!   curtains add up like translucent light instead of cutting dark silhouettes; above the arc the
//!   emission decays tall and soft;
//! - each curtain is ~68 % **volumetric veil** (wide, billowing folds from multi-octave smooth
//!   noise, leaning gently with height) and ~32 % **ray drapes**: broad, softly modulated
//!   field-aligned columns (`0.72..1.08`, wavelengths ≥ 3 % of the screen height) sampled at
//!   `x_field = x + 0.14 · h_above`, so they lean slightly and shimmer sideways like silk;
//! - the altitude emission spectrum, mapped strictly to the height above the rim: a faint N₂
//!   pink-magenta fringe on the brightest folds, the 557.7 nm oxygen emerald turning glacial teal
//!   through the lower curtain, and the high 630.0 nm violet-crimson crown dissolving into the sky.
//!
//! The vertical profiles × spectrum are per-curtain compact `u16` lookup tables (quarter-pixel
//! steps), veil and rays per-frame 1-D tables with incremental periodic value noise. Wide screens
//! (`>= 2560 px`) evaluate curtains on a `16 × 8` Q5 (1/32 LSB, 2× finer than the 4×4 Bayer step)
//! coarse grid, diff exact 4-corner Q5 tiles against the previous frame to skip bit-identical
//! tiles, and fuse bilinear upsampling + native-4K sky/stars + Bayer4 dithering + BGRA packing in
//! an AVX2 (with portable fallback) streaming pass. Everything outside the band is the cached
//! backdrop, and incremental frames redraw only the band (`LiveDirty::Band`).

use super::{live_pool, lock, split_rows, with_row_px, DirtyRect, LiveDirty};
use std::sync::Mutex;

/// Zenith `#020610` and horizon `#051120` of the arctic midnight sky.
const SKY_ZENITH: [f32; 3] = [2.0, 6.0, 16.0];
const SKY_HORIZON: [f32; 3] = [5.0, 17.0, 32.0];

/// Pinpoint stars baked into the backdrop (upper 75 % of the sky).
const STAR_COUNT: u32 = 140;

/// Emission colours (8-bit RGB).
const N2_FRINGE: [f32; 3] = [224.0, 64.0, 160.0]; // #e040a0
const O_GREEN: [f32; 3] = [32.0, 255.0, 136.0]; // #20ff88
const O_GREEN_DEEP: [f32; 3] = [24.0, 224.0, 112.0]; // #18e070
const GLACIAL_TEAL: [f32; 3] = [0.0, 216.0, 192.0]; // #00d8c0
const O_VIOLET: [f32; 3] = [146.0, 56.0, 255.0]; // #9238ff
const O_CRIMSON: [f32; 3] = [184.0, 50.0, 128.0]; // #b83280

/// Ray tilt: `x_field = x + 0.14 · h_above`, as a Q16 factor on Q8 heights.
const TILT_Q16: i32 = 36; // 36 / 256 = 0.1406
/// The veil leans less than the rays (`0.05 · h_above`), so the two layers read as depth.
const VEIL_TILT_Q16: i32 = 13;
/// Share of the light in the soft veil and in the ray drapes.
const VEIL_SHARE: f32 = 0.68;
const RAY_SHARE: f32 = 0.32;
/// Largest Q10 brightness of a veil / ray table entry.
const DRAPE_MAX: i32 = 2047;

/// One hanging curtain (fractions of the screen size; phase speeds per scene clock unit).
struct Curtain {
    /// Mean rim altitude (fraction of `h` from the top).
    base: f32,
    /// Rim undulation amplitude.
    amp: f32,
    /// Curtain height `H` above the rim.
    height: f32,
    /// Horizontal extent (soft ends).
    x0: f32,
    x1: f32,
    /// S-curve spatial frequencies (cycles per screen width) and drift speeds.
    f1: f32,
    f2: f32,
    s1: f32,
    s2: f32,
    ph: f32,
    gain: f32,
}

const CURTAINS: [Curtain; 3] = [
    // Background crown: higher, dimmer, wide.
    Curtain { base: 0.50, amp: 0.055, height: 0.30, x0: 0.04, x1: 0.98, f1: 0.85, f2: 1.9, s1: 0.13, s2: 0.09, ph: 2.1, gain: 0.55 },
    // Main curtain, sweeping from the left.
    Curtain { base: 0.60, amp: 0.07, height: 0.34, x0: -0.08, x1: 0.78, f1: 1.1, f2: 2.3, s1: 0.18, s2: 0.11, ph: 0.0, gain: 1.0 },
    // Lower fold on the right.
    Curtain { base: 0.67, amp: 0.05, height: 0.28, x0: 0.34, x1: 1.10, f1: 1.4, f2: 2.9, s1: 0.15, s2: 0.12, ph: 4.0, gain: 0.82 },
];

/// Feathered underside below the arc: Gaussian σ as a fraction of `h` ...
const RIM_SIGMA: f32 = 0.0085;
/// ... plus a faint exponential bloom (share, decay length as a fraction of `h`) ...
const BLOOM_SHARE: f32 = 0.30;
const BLOOM_LEN: f32 = 0.034;
/// ... that fades out smoothly this far below the arc (fraction of `h`).
const BELOW_REACH: f32 = 0.13;
/// Crown cut-off (fraction of the curtain height).
const CROWN_TOP: f32 = 1.15;
/// From this width the curtains are sampled on a coarse `COL_STEP × ROW_STEP` grid and fused
/// bilinearly over the native-resolution sky + stars (aurora features are ≥ 18–72 px wide at 4K).
const HALF_RATE_MIN_W: usize = 2560;
/// Coarse horizontal cell spacing on wide screens (16 px = one full 256-bit AVX2 register per cell).
const COL_STEP: usize = 16;
/// Coarse vertical row spacing on wide screens (power of two).
const ROW_STEP: usize = 8;
/// Drape horizontal sampling stride on wide screens (power of two, linearly filled).
const DRAPE_STEP: usize = 4;

/// Per-curtain lookup tables, rebuilt when the screen height changes.
struct CurtainLut {
    /// Q8 offset of the first entry relative to the rim (`y_q8 - rim_q8`, negative = above).
    lo_q8: i32,
    /// Last valid Q8 offset (below the rim), kept for unit tests.
    #[cfg(test)]
    hi_q8: i32,
    /// Active Q8 bounds after trimming sub-threshold (`<= 8` Q8) dead tails.
    active_lo_q8: i32,
    active_hi_q8: i32,
    /// Interleaved `[veil_r, veil_g, veil_b, ray_r, ray_g, ray_b]` (Q8 levels, quarter-pixel steps)
    /// so each curtain sample hits a single cache line.
    vr: Vec<[u16; 6]>,
    /// Veil-only view kept for unit tests (`emission_spectrum_follows_altitude`).
    #[cfg(test)]
    veil: Vec<[u16; 3]>,
    /// N₂ pink fringe (only the rim), Q8 levels.
    fringe: Vec<[u16; 3]>,
    /// Active index range `[fringe_lo, fringe_hi)` where `fringe[idx][0] != 0`.
    fringe_lo: usize,
    fringe_hi: usize,
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn lerp3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]
}

/// Emission colour at `hf` = height above the rim / curtain height.
fn emission(hf: f32) -> [f32; 3] {
    if hf <= 0.28 {
        lerp3(O_GREEN, O_GREEN_DEEP, smoothstep(0.0, 0.28, hf))
    } else if hf <= 0.48 {
        lerp3(O_GREEN_DEEP, GLACIAL_TEAL, smoothstep(0.28, 0.48, hf))
    } else if hf <= 0.66 {
        lerp3(GLACIAL_TEAL, O_VIOLET, smoothstep(0.48, 0.66, hf))
    } else {
        lerp3(O_VIOLET, O_CRIMSON, smoothstep(0.66, 1.0, hf))
    }
}

/// Brightness at the lower border relative to the emission peak just above it.
const EDGE_LEVEL: f32 = 0.5;
/// The emission peaks this far above the border (fraction of the curtain height).
const PEAK_HF: f32 = 0.07;

/// Soft rise from the lower border (`EDGE_LEVEL`) to the emission peak at `PEAK_HF`.
fn rise(hf: f32) -> f32 {
    EDGE_LEVEL + (1.0 - EDGE_LEVEL) * smoothstep(0.0, PEAK_HF, hf)
}

/// Veil brightness above the rim: the soft 557.7 nm body plus the faint, diffuse 630.0 nm layer
/// higher up, fading out at the crown.
fn profile_veil(hf: f32) -> f32 {
    let green = rise(hf) * (0.45 * (-hf / 0.12).exp() + 0.55 * (-hf / 0.42).exp());
    let red_layer = 0.20 * (-((hf - 0.70) / 0.24).powi(2)).exp();
    (green + red_layer) * (1.0 - smoothstep(0.88, CROWN_TOP, hf))
}

/// Ray brightness above the rim: the drapes reach higher than the veil body.
fn profile_ray(hf: f32) -> f32 {
    let green = rise(hf) * (-hf / 0.36).exp();
    let red_layer = 0.26 * (-((hf - 0.72) / 0.22).powi(2)).exp();
    (green + red_layer) * (1.0 - smoothstep(0.92, CROWN_TOP, hf))
}

/// Brightness `d` px below the rim (`EDGE_LEVEL` at the rim): a wide Gaussian feather plus a
/// faint exponential bloom, faded to zero at `reach`.
fn profile_below(d: f32, sigma: f32, bloom_len: f32, reach: f32) -> f32 {
    let g = (-(d * d) / (2.0 * sigma * sigma)).exp();
    let b = (-d / bloom_len).exp() * (1.0 - smoothstep(0.55 * reach, reach, d));
    EDGE_LEVEL * ((1.0 - BLOOM_SHARE) * g + BLOOM_SHARE * b)
}

impl CurtainLut {
    fn build(c: &Curtain, h: u32) -> Self {
        let hf_px = c.height * h as f32;
        let sigma = (RIM_SIGMA * h as f32).max(1.2);
        let bloom_len = (BLOOM_LEN * h as f32).max(2.0);
        let reach = (BELOW_REACH * h as f32).max(4.0 * sigma);
        let lo_q8 = -((hf_px * CROWN_TOP * 256.0) as i32);
        let hi_q8 = (reach * 256.0) as i32;
        let n = ((hi_q8 - lo_q8) >> 6) as usize + 1;
        let mut vr_vec = Vec::with_capacity(n);
        #[cfg(test)]
        let mut veil = Vec::with_capacity(n);
        let mut fringe = Vec::with_capacity(n);
        let mut active_lo_idx = n;
        let mut active_hi_idx = 0usize;
        let mut fringe_lo = n;
        let mut fringe_hi = 0usize;
        // Trim sub-threshold tails (<= 8 in Q8 -> <= 0.06/255 at peak DRAPE_MAX, invisible).
        const TRIM_Q8: u16 = 8;
        for i in 0..n {
            let d = ((lo_q8 + ((i as i32) << 6)) as f32 + 32.0) / 256.0; // px, + below the rim
            let (vv, vr, hf, fw) = if d >= 0.0 {
                let v = profile_below(d, sigma, bloom_len, reach);
                // The N₂ pink stays on the Gaussian feather (not the wide bloom).
                (v, v, 0.0, 0.22 * EDGE_LEVEL * (-(d * d) / (2.0 * sigma * sigma)).exp())
            } else {
                let hf = -d / hf_px;
                let v = profile_veil(hf);
                // Soft pink haze over the lowest 8 %, 22 % strength at the border.
                (v, profile_ray(hf), hf, 0.22 * EDGE_LEVEL * (1.0 - smoothstep(0.0, 0.08, hf)))
            };
            let col = emission(hf);
            let v_rgb = col.map(|ch| (ch * vv * VEIL_SHARE * 256.0).round().clamp(0.0, 65535.0) as u16);
            let r_rgb = col.map(|ch| (ch * vr * RAY_SHARE * 256.0).round().clamp(0.0, 65535.0) as u16);
            let f_rgb = N2_FRINGE.map(|ch| (ch * fw * 256.0).round().clamp(0.0, 65535.0) as u16);
            if v_rgb[0] > TRIM_Q8
                || v_rgb[1] > TRIM_Q8
                || v_rgb[2] > TRIM_Q8
                || r_rgb[0] > TRIM_Q8
                || r_rgb[1] > TRIM_Q8
                || r_rgb[2] > TRIM_Q8
                || f_rgb[0] > TRIM_Q8
            {
                if active_lo_idx == n {
                    active_lo_idx = i;
                }
                active_hi_idx = i;
            }
            if f_rgb[0] != 0 {
                if fringe_lo == n {
                    fringe_lo = i;
                }
                fringe_hi = i + 1;
            }
            vr_vec.push([v_rgb[0], v_rgb[1], v_rgb[2], r_rgb[0], r_rgb[1], r_rgb[2]]);
            #[cfg(test)]
            veil.push(v_rgb);
            fringe.push(f_rgb);
        }
        let (active_lo_q8, active_hi_q8) = if active_lo_idx <= active_hi_idx {
            (
                lo_q8 + ((active_lo_idx as i32) << 6),
                (lo_q8 + (((active_hi_idx as i32) + 1) << 6) - 1).min(hi_q8),
            )
        } else {
            (1, 0)
        };
        Self {
            lo_q8,
            #[cfg(test)]
            hi_q8,
            active_lo_q8,
            active_hi_q8,
            vr: vr_vec,
            #[cfg(test)]
            veil,
            fringe,
            fringe_lo,
            fringe_hi,
        }
    }
}

/// 4×4 ordered Bayer dither offsets in Q8 (`[-120, +120]`, zero DC bias, `[-15/32, +15/32)` LSB).
const BAYER4: [[i32; 4]; 4] = [
    [-120, 8, -88, 40],
    [72, -56, 104, -24],
    [-72, 56, -104, 24],
    [120, -8, 88, -40],
];

/// Pre-shifted Q5 Bayer offsets `(BAYER4[y&3][x&3] + 128) >> 3` (exact since all entries are
/// multiples of 8: `((sky_q8 >> 3) + dith_q5) >> 5 === (sky_q8 + bayer_q8 + 128) >> 8`).
/// Q5 (1/32 LSB) is 2× finer than the 4×4 Bayer matrix's 1/16 LSB step, so every dither
/// transition occurs on the exact 144 Hz frame while eliminating sub-dither false tile redraws.
const BAYER4_Q5_BIAS: [[u16; 4]; 4] = [
    [1, 17, 5, 21],
    [25, 9, 29, 13],
    [7, 23, 3, 19],
    [31, 15, 27, 11],
];

#[inline(always)]
fn bayer_q8(x: usize, y: usize) -> i32 {
    BAYER4[y & 3][x & 3]
}

#[inline(always)]
fn dither_q8_u8(val_q8: i32, x: usize, y: usize) -> u32 {
    ((val_q8 + bayer_q8(x, y) + 128) >> 8).clamp(0, 255) as u32
}

fn hash32(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^ (x >> 16)
}

fn rnd(i: u32, salt: u32) -> f32 {
    (hash32(i.wrapping_mul(0x9e37_79b9) ^ salt.wrapping_mul(0x85eb_ca6b)) >> 8) as f32 / (1u32 << 24) as f32
}

/// Incremental periodic 1-D value noise walker in `[0, 1]` (cell size 1, quintic fade, wrapping
/// modulo `period` so `phase = 0.0` and `phase = 1000.0` match seamlessly with zero wrap teleport).
/// Avoids per-column `floor`/`rem_euclid`/`hash32` by advancing cell endpoints only on crossings.
struct Noise1Walk {
    t: f64,
    dt: f64,
    period: u32,
    salt: u32,
    k1: u32,
    a: f32,
    b: f32,
}

impl Noise1Walk {
    fn new(arg0: f64, dt: f64, period: u32, salt: u32) -> Self {
        let p = period.max(1);
        let xi = arg0.floor();
        let t = arg0 - xi;
        let k0 = (xi as i64).rem_euclid(i64::from(p)) as u32;
        let k1 = (k0 + 1) % p;
        let (a, b) = (rnd(k0, salt), rnd(k1, salt));
        Self { t, dt, period: p, salt, k1, a, b }
    }

    #[inline(always)]
    fn next(&mut self) -> f32 {
        let tf = self.t as f32;
        let f = tf * tf * tf * (tf * (tf * 6.0 - 15.0) + 10.0);
        let v = self.a + (self.b - self.a) * f;
        self.t += self.dt;
        if self.t >= 1.0 {
            let steps = self.t as u32;
            self.t -= f64::from(steps);
            if steps == 1 {
                self.k1 = (self.k1 + 1) % self.period;
                self.a = self.b;
                self.b = rnd(self.k1, self.salt);
            } else {
                let k0 = (self.k1 + steps - 1) % self.period;
                self.k1 = (k0 + 1) % self.period;
                self.a = rnd(k0, self.salt);
                self.b = rnd(self.k1, self.salt);
            }
        }
        v
    }
}

/// `sin(a0 + n·da)` for n = 0, 1, 2, … by complex rotation (f64: drift < 1e-12 over 10k steps).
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

/// One coarse row of curtain light in Q7 `u16` (`0..=65535` = `0..=511.99` 8-bit levels, zero
/// highlight clipping, 2.9 KB total at 4K so `above` + `below` stay 100% in L1d cache).
#[derive(Default)]
struct CoarseRow {
    r: Vec<u16>,
    g: Vec<u16>,
    b: Vec<u16>,
    /// Active sample index span `[lo, hi)` where at least one channel is non-zero (`lo >= hi` = empty).
    lo: usize,
    hi: usize,
}

impl CoarseRow {
    fn ensure(&mut self, n: usize) {
        if self.r.len() < n {
            self.r.resize(n, 0);
            self.g.resize(n, 0);
            self.b.resize(n, 0);
        }
    }

    #[inline]
    fn clear_active(&mut self) {
        if self.lo < self.hi {
            self.r[self.lo..self.hi].fill(0);
            self.g[self.lo..self.hi].fill(0);
            self.b[self.lo..self.hi].fill(0);
        }
        self.lo = self.r.len();
        self.hi = 0;
    }
}

/// Fill `[x0..x1)` of a row with the 4-pixel `sky_pat` plus any stars in `[x0..x1)`.
#[inline]
fn fill_bg_range(out: &mut [u32], x0: usize, x1: usize, pat: &[u32; 4], stars: &[(u32, u32)]) {
    if x0 >= x1 {
        return;
    }
    let mut x = x0;
    while x < x1 && (x & 3) != 0 {
        out[x] = pat[x & 3];
        x += 1;
    }
    let end4 = x + ((x1 - x) & !3);
    for c in out[x..end4].as_chunks_mut::<4>().0 {
        c.copy_from_slice(pat);
    }
    for xx in end4..x1 {
        out[xx] = pat[xx & 3];
    }
    for &(sx, v) in stars {
        let sx = sx as usize;
        if sx >= x1 {
            break;
        }
        if sx >= x0 {
            out[sx] = v;
        }
    }
}

#[inline(always)]
fn pack_q5_px(base_q5: [u16; 3], l_q5: [u16; 3], dith_q5: u16) -> u32 {
    let r = ((u32::from(base_q5[0]) + u32::from(l_q5[0]) + u32::from(dith_q5)) >> 5).min(255);
    let g = ((u32::from(base_q5[1]) + u32::from(l_q5[1]) + u32::from(dith_q5)) >> 5).min(255);
    let b = ((u32::from(base_q5[2]) + u32::from(l_q5[2]) + u32::from(dith_q5)) >> 5).min(255);
    0xFF00_0000 | (r << 16) | (g << 8) | b
}

/// Full-screen coarse light grid in Q7 `u16` (`ny × nx` per channel; ~390 KB at 4K with 16×8
/// cells). Two grids (`cur_grid`, `prev_grid`) are ping-ponged so incremental frames diff exact
/// Q7 (1/128 LSB) cell corners and skip every 16×8 tile whose 4 corners are bit-for-bit unchanged.
#[derive(Default)]
struct CoarseGrid {
    nx: usize,
    ny: usize,
    r: Vec<u16>,
    g: Vec<u16>,
    b: Vec<u16>,
    /// Active coarse-row range `[gy_lo, gy_hi)` that may contain non-zero entries.
    gy_lo: usize,
    gy_hi: usize,
}

impl CoarseGrid {
    fn ensure(&mut self, nx: usize, ny: usize) {
        let len = nx * ny;
        if self.nx != nx || self.ny != ny || self.r.len() != len {
            self.nx = nx;
            self.ny = ny;
            self.r.clear();
            self.r.resize(len, 0);
            self.g.clear();
            self.g.resize(len, 0);
            self.b.clear();
            self.b.resize(len, 0);
            self.gy_lo = 0;
            self.gy_hi = 0;
        }
    }

    fn clear_active(&mut self) {
        if self.gy_lo < self.gy_hi {
            let a = self.gy_lo * self.nx;
            let b = self.gy_hi * self.nx;
            self.r[a..b].fill(0);
            self.g[a..b].fill(0);
            self.b[a..b].fill(0);
        }
        self.gy_lo = 0;
        self.gy_hi = 0;
    }

    #[inline(always)]
    fn row_r(&self, gy: usize) -> &[u16] {
        let o = gy * self.nx;
        &self.r[o..o + self.nx]
    }
    #[inline(always)]
    fn row_g(&self, gy: usize) -> &[u16] {
        let o = gy * self.nx;
        &self.g[o..o + self.nx]
    }
    #[inline(always)]
    fn row_b(&self, gy: usize) -> &[u16] {
        let o = gy * self.nx;
        &self.b[o..o + self.nx]
    }
}

/// Fused AVX2 horizontal bilinear upsample (`COL_STEP = 16`, 1 cell = 16 px = 1 full YMM register)
/// plus vertical lerp from `(above, below)` + sky add + Bayer4 dither + BGRA pack for ALL changed
/// cell runs on one row, hoisting AVX2 vector constants once per row instead of once per run.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn composite_runs_step16_avx2(
    out: &mut [u32],
    ar: &[u16],
    ag: &[u16],
    ab: &[u16],
    br: &[u16],
    bg: &[u16],
    bb: &[u16],
    wa: u32,
    wb: u32,
    runs: &[(u16, u16)],
    full_cells: usize,
    sky_q5: [u16; 3],
    dith_q5: [u16; 4],
    pat: &[u32; 4],
) {
    use std::arch::x86_64::*;
    const SH: u32 = ROW_STEP.trailing_zeros();
    const HALF: u32 = 1u32 << (SH - 1);
    #[inline(always)]
    fn ly(a: u16, b: u16, wa: u32, wb: u32) -> u16 {
        ((u32::from(a) * wa + u32::from(b) * wb + HALF) >> SH) as u16
    }

    let w_k = _mm256_setr_epi16(
        0, 2048, 4096, 6144, 8192, 10240, 12288, 14336,
        16384, 18432, 20480, 22528, 24576, 26624, 28672, 30720,
    );
    let sd_r = _mm256_setr_epi16(
        (sky_q5[0] + dith_q5[0]) as i16, (sky_q5[0] + dith_q5[1]) as i16, (sky_q5[0] + dith_q5[2]) as i16, (sky_q5[0] + dith_q5[3]) as i16,
        (sky_q5[0] + dith_q5[0]) as i16, (sky_q5[0] + dith_q5[1]) as i16, (sky_q5[0] + dith_q5[2]) as i16, (sky_q5[0] + dith_q5[3]) as i16,
        (sky_q5[0] + dith_q5[0]) as i16, (sky_q5[0] + dith_q5[1]) as i16, (sky_q5[0] + dith_q5[2]) as i16, (sky_q5[0] + dith_q5[3]) as i16,
        (sky_q5[0] + dith_q5[0]) as i16, (sky_q5[0] + dith_q5[1]) as i16, (sky_q5[0] + dith_q5[2]) as i16, (sky_q5[0] + dith_q5[3]) as i16,
    );
    let sd_g = _mm256_setr_epi16(
        (sky_q5[1] + dith_q5[0]) as i16, (sky_q5[1] + dith_q5[1]) as i16, (sky_q5[1] + dith_q5[2]) as i16, (sky_q5[1] + dith_q5[3]) as i16,
        (sky_q5[1] + dith_q5[0]) as i16, (sky_q5[1] + dith_q5[1]) as i16, (sky_q5[1] + dith_q5[2]) as i16, (sky_q5[1] + dith_q5[3]) as i16,
        (sky_q5[1] + dith_q5[0]) as i16, (sky_q5[1] + dith_q5[1]) as i16, (sky_q5[1] + dith_q5[2]) as i16, (sky_q5[1] + dith_q5[3]) as i16,
        (sky_q5[1] + dith_q5[0]) as i16, (sky_q5[1] + dith_q5[1]) as i16, (sky_q5[1] + dith_q5[2]) as i16, (sky_q5[1] + dith_q5[3]) as i16,
    );
    let sd_b = _mm256_setr_epi16(
        (sky_q5[2] + dith_q5[0]) as i16, (sky_q5[2] + dith_q5[1]) as i16, (sky_q5[2] + dith_q5[2]) as i16, (sky_q5[2] + dith_q5[3]) as i16,
        (sky_q5[2] + dith_q5[0]) as i16, (sky_q5[2] + dith_q5[1]) as i16, (sky_q5[2] + dith_q5[2]) as i16, (sky_q5[2] + dith_q5[3]) as i16,
        (sky_q5[2] + dith_q5[0]) as i16, (sky_q5[2] + dith_q5[1]) as i16, (sky_q5[2] + dith_q5[2]) as i16, (sky_q5[2] + dith_q5[3]) as i16,
        (sky_q5[2] + dith_q5[0]) as i16, (sky_q5[2] + dith_q5[1]) as i16, (sky_q5[2] + dith_q5[2]) as i16, (sky_q5[2] + dith_q5[3]) as i16,
    );
    let ff16 = _mm256_set1_epi16(255);
    let pat_v = _mm256_setr_epi32(
        pat[0] as i32, pat[1] as i32, pat[2] as i32, pat[3] as i32,
        pat[0] as i32, pat[1] as i32, pat[2] as i32, pat[3] as i32,
    );
    let out_ptr = out.as_mut_ptr();

    if wb == 0 {
        for &(r0_u, r1_u) in runs {
            let gx_lo = usize::from(r0_u);
            let gx_hi = usize::from(r1_u).min(full_cells);
            if gx_lo >= gx_hi {
                continue;
            }
            let mut r0 = *ar.get_unchecked(gx_lo);
            let mut g0 = *ag.get_unchecked(gx_lo);
            let mut b0 = *ab.get_unchecked(gx_lo);
            for gx in gx_lo..gx_hi {
                let r1 = *ar.get_unchecked(gx + 1);
                let g1 = *ag.get_unchecked(gx + 1);
                let b1 = *ab.get_unchecked(gx + 1);
                let dst_p = out_ptr.add(gx * 16) as *mut __m256i;
                if (r0 | r1 | g0 | g1 | b0 | b1) == 0 {
                    _mm256_storeu_si256(dst_p, pat_v);
                    _mm256_storeu_si256(dst_p.add(1), pat_v);
                    continue;
                }
                let r16 = _mm256_srli_epi16::<5>(_mm256_add_epi16(
                    _mm256_add_epi16(_mm256_set1_epi16(r0 as i16), _mm256_mulhrs_epi16(_mm256_set1_epi16((r1 as i16).wrapping_sub(r0 as i16)), w_k)),
                    sd_r,
                ));
                let g16 = _mm256_srli_epi16::<5>(_mm256_add_epi16(
                    _mm256_add_epi16(_mm256_set1_epi16(g0 as i16), _mm256_mulhrs_epi16(_mm256_set1_epi16((g1 as i16).wrapping_sub(g0 as i16)), w_k)),
                    sd_g,
                ));
                let b16 = _mm256_srli_epi16::<5>(_mm256_add_epi16(
                    _mm256_add_epi16(_mm256_set1_epi16(b0 as i16), _mm256_mulhrs_epi16(_mm256_set1_epi16((b1 as i16).wrapping_sub(b0 as i16)), w_k)),
                    sd_b,
                ));
                let br_p = _mm256_packus_epi16(b16, r16);
                let ga_p = _mm256_packus_epi16(g16, ff16);
                let bg_lo = _mm256_unpacklo_epi8(br_p, ga_p);
                let ra_hi = _mm256_unpackhi_epi8(br_p, ga_p);
                let px_a = _mm256_unpacklo_epi16(bg_lo, ra_hi);
                let px_b = _mm256_unpackhi_epi16(bg_lo, ra_hi);
                _mm256_storeu_si256(dst_p, _mm256_permute2x128_si256::<0x20>(px_a, px_b));
                _mm256_storeu_si256(dst_p.add(1), _mm256_permute2x128_si256::<0x31>(px_a, px_b));
                r0 = r1;
                g0 = g1;
                b0 = b1;
            }
        }
    } else {
        for &(r0_u, r1_u) in runs {
            let gx_lo = usize::from(r0_u);
            let gx_hi = usize::from(r1_u).min(full_cells);
            if gx_lo >= gx_hi {
                continue;
            }
            let mut r0 = ly(*ar.get_unchecked(gx_lo), *br.get_unchecked(gx_lo), wa, wb);
            let mut g0 = ly(*ag.get_unchecked(gx_lo), *bg.get_unchecked(gx_lo), wa, wb);
            let mut b0 = ly(*ab.get_unchecked(gx_lo), *bb.get_unchecked(gx_lo), wa, wb);
            for gx in gx_lo..gx_hi {
                let r1 = ly(*ar.get_unchecked(gx + 1), *br.get_unchecked(gx + 1), wa, wb);
                let g1 = ly(*ag.get_unchecked(gx + 1), *bg.get_unchecked(gx + 1), wa, wb);
                let b1 = ly(*ab.get_unchecked(gx + 1), *bb.get_unchecked(gx + 1), wa, wb);
                let dst_p = out_ptr.add(gx * 16) as *mut __m256i;
                if (r0 | r1 | g0 | g1 | b0 | b1) == 0 {
                    _mm256_storeu_si256(dst_p, pat_v);
                    _mm256_storeu_si256(dst_p.add(1), pat_v);
                    continue;
                }
                let r16 = _mm256_srli_epi16::<5>(_mm256_add_epi16(
                    _mm256_add_epi16(_mm256_set1_epi16(r0 as i16), _mm256_mulhrs_epi16(_mm256_set1_epi16((r1 as i16).wrapping_sub(r0 as i16)), w_k)),
                    sd_r,
                ));
                let g16 = _mm256_srli_epi16::<5>(_mm256_add_epi16(
                    _mm256_add_epi16(_mm256_set1_epi16(g0 as i16), _mm256_mulhrs_epi16(_mm256_set1_epi16((g1 as i16).wrapping_sub(g0 as i16)), w_k)),
                    sd_g,
                ));
                let b16 = _mm256_srli_epi16::<5>(_mm256_add_epi16(
                    _mm256_add_epi16(_mm256_set1_epi16(b0 as i16), _mm256_mulhrs_epi16(_mm256_set1_epi16((b1 as i16).wrapping_sub(b0 as i16)), w_k)),
                    sd_b,
                ));
                let br_p = _mm256_packus_epi16(b16, r16);
                let ga_p = _mm256_packus_epi16(g16, ff16);
                let bg_lo = _mm256_unpacklo_epi8(br_p, ga_p);
                let ra_hi = _mm256_unpackhi_epi8(br_p, ga_p);
                let px_a = _mm256_unpacklo_epi16(bg_lo, ra_hi);
                let px_b = _mm256_unpackhi_epi16(bg_lo, ra_hi);
                _mm256_storeu_si256(dst_p, _mm256_permute2x128_si256::<0x20>(px_a, px_b));
                _mm256_storeu_si256(dst_p.add(1), _mm256_permute2x128_si256::<0x31>(px_a, px_b));
                r0 = r1;
                g0 = g1;
                b0 = b1;
            }
        }
    }
}

/// Portable scalar fallback for `COL_STEP = 16` (exact same Q7 bilinear + Bayer4 math).
#[inline]
#[allow(clippy::too_many_arguments)]
fn composite_run_step16_scalar(
    out: &mut [u32],
    ar: &[u16],
    ag: &[u16],
    ab: &[u16],
    br: &[u16],
    bg: &[u16],
    bb: &[u16],
    wa: u32,
    wb: u32,
    gx_lo: usize,
    gx_hi: usize,
    sky_q7: [u16; 3],
    dith_q7: [u16; 4],
    pat: &[u32; 4],
) {
    const SH: u32 = ROW_STEP.trailing_zeros();
    const HALF: u32 = 1u32 << (SH - 1);
    let ly = |a: u16, b: u16| -> u16 {
        if wb == 0 { a } else { ((u32::from(a) * wa + u32::from(b) * wb + HALF) >> SH) as u16 }
    };
    let mut r0 = ly(ar[gx_lo], br[gx_lo]);
    let mut g0 = ly(ag[gx_lo], bg[gx_lo]);
    let mut b0 = ly(ab[gx_lo], bb[gx_lo]);
    for gx in gx_lo..gx_hi {
        let (r1, g1, b1) = (ly(ar[gx + 1], br[gx + 1]), ly(ag[gx + 1], bg[gx + 1]), ly(ab[gx + 1], bb[gx + 1]));
        let base_x = gx * 16;
        if (r0 | r1 | g0 | g1 | b0 | b1) == 0 {
            for c in out[base_x..base_x + 16].as_chunks_mut::<4>().0 {
                c.copy_from_slice(pat);
            }
            r0 = r1;
            g0 = g1;
            b0 = b1;
            continue;
        }
        let (dr, dg, db) = (i32::from(r1) - i32::from(r0), i32::from(g1) - i32::from(g0), i32::from(b1) - i32::from(b0));
        for k in 0..16 {
            let rv = (i32::from(r0) + ((dr * k as i32 + 8) >> 4)) as u16;
            let gv = (i32::from(g0) + ((dg * k as i32 + 8) >> 4)) as u16;
            let bv = (i32::from(b0) + ((db * k as i32 + 8) >> 4)) as u16;
            out[base_x + k] = pack_q5_px(sky_q7, [rv, gv, bv], dith_q7[k & 3]);
        }
        r0 = r1;
        g0 = g1;
        b0 = b1;
    }
}

/// Fused AVX2 compositing for `COL_STEP = 1` (16 px/iter) on `< 2560`-wide screens.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn composite_step1_avx2(
    out: &mut [u32],
    lr: &[u16],
    lg: &[u16],
    lb: &[u16],
    x_lo: usize,
    x_hi: usize,
    sky_q7: [u16; 3],
    dith_q7: [u16; 4],
) {
    use std::arch::x86_64::*;
    let mut x = x_lo;
    while x < x_hi && (x & 3) != 0 {
        out[x] = pack_q5_px(sky_q7, [lr[x], lg[x], lb[x]], dith_q7[x & 3]);
        x += 1;
    }
    let sd_r = _mm256_setr_epi16(
        (sky_q7[0] + dith_q7[0]) as i16, (sky_q7[0] + dith_q7[1]) as i16, (sky_q7[0] + dith_q7[2]) as i16, (sky_q7[0] + dith_q7[3]) as i16,
        (sky_q7[0] + dith_q7[0]) as i16, (sky_q7[0] + dith_q7[1]) as i16, (sky_q7[0] + dith_q7[2]) as i16, (sky_q7[0] + dith_q7[3]) as i16,
        (sky_q7[0] + dith_q7[0]) as i16, (sky_q7[0] + dith_q7[1]) as i16, (sky_q7[0] + dith_q7[2]) as i16, (sky_q7[0] + dith_q7[3]) as i16,
        (sky_q7[0] + dith_q7[0]) as i16, (sky_q7[0] + dith_q7[1]) as i16, (sky_q7[0] + dith_q7[2]) as i16, (sky_q7[0] + dith_q7[3]) as i16,
    );
    let sd_g = _mm256_setr_epi16(
        (sky_q7[1] + dith_q7[0]) as i16, (sky_q7[1] + dith_q7[1]) as i16, (sky_q7[1] + dith_q7[2]) as i16, (sky_q7[1] + dith_q7[3]) as i16,
        (sky_q7[1] + dith_q7[0]) as i16, (sky_q7[1] + dith_q7[1]) as i16, (sky_q7[1] + dith_q7[2]) as i16, (sky_q7[1] + dith_q7[3]) as i16,
        (sky_q7[1] + dith_q7[0]) as i16, (sky_q7[1] + dith_q7[1]) as i16, (sky_q7[1] + dith_q7[2]) as i16, (sky_q7[1] + dith_q7[3]) as i16,
        (sky_q7[1] + dith_q7[0]) as i16, (sky_q7[1] + dith_q7[1]) as i16, (sky_q7[1] + dith_q7[2]) as i16, (sky_q7[1] + dith_q7[3]) as i16,
    );
    let sd_b = _mm256_setr_epi16(
        (sky_q7[2] + dith_q7[0]) as i16, (sky_q7[2] + dith_q7[1]) as i16, (sky_q7[2] + dith_q7[2]) as i16, (sky_q7[2] + dith_q7[3]) as i16,
        (sky_q7[2] + dith_q7[0]) as i16, (sky_q7[2] + dith_q7[1]) as i16, (sky_q7[2] + dith_q7[2]) as i16, (sky_q7[2] + dith_q7[3]) as i16,
        (sky_q7[2] + dith_q7[0]) as i16, (sky_q7[2] + dith_q7[1]) as i16, (sky_q7[2] + dith_q7[2]) as i16, (sky_q7[2] + dith_q7[3]) as i16,
        (sky_q7[2] + dith_q7[0]) as i16, (sky_q7[2] + dith_q7[1]) as i16, (sky_q7[2] + dith_q7[2]) as i16, (sky_q7[2] + dith_q7[3]) as i16,
    );
    let ff16 = _mm256_set1_epi16(255);
    let out_ptr = out.as_mut_ptr();
    while x + 16 <= x_hi {
        let r16 = _mm256_srli_epi16::<5>(_mm256_add_epi16(_mm256_loadu_si256(lr.as_ptr().add(x) as *const __m256i), sd_r));
        let g16 = _mm256_srli_epi16::<5>(_mm256_add_epi16(_mm256_loadu_si256(lg.as_ptr().add(x) as *const __m256i), sd_g));
        let b16 = _mm256_srli_epi16::<5>(_mm256_add_epi16(_mm256_loadu_si256(lb.as_ptr().add(x) as *const __m256i), sd_b));
        let br = _mm256_packus_epi16(b16, r16);
        let ga = _mm256_packus_epi16(g16, ff16);
        let bg_lo = _mm256_unpacklo_epi8(br, ga);
        let ra_hi = _mm256_unpackhi_epi8(br, ga);
        let px_a = _mm256_unpacklo_epi16(bg_lo, ra_hi);
        let px_b = _mm256_unpackhi_epi16(bg_lo, ra_hi);
        let dst_p = out_ptr.add(x) as *mut __m256i;
        _mm256_storeu_si256(dst_p, _mm256_permute2x128_si256::<0x20>(px_a, px_b));
        _mm256_storeu_si256(dst_p.add(1), _mm256_permute2x128_si256::<0x31>(px_a, px_b));
        x += 16;
    }
    while x < x_hi {
        out[x] = pack_q5_px(sky_q7, [lr[x], lg[x], lb[x]], dith_q7[x & 3]);
        x += 1;
    }
}

/// A baked star: sub-pixel position + brightness.
#[derive(Clone, Copy)]
struct SkyStar {
    x: f32,
    y: f32,
    lum: f32,
    tint: [f32; 3],
}

pub struct BorealisEngine {
    size: (u32, u32),
    /// Unquantized sky colour of each row (Q5 RGB, `sky_q8 >> 3`), exact match with `sky_pat` via `BAYER4_Q5_BIAS`.
    sky_q5: Vec<[u16; 3]>,
    /// Dithered sky of each row: the gradient is constant along a row, so with the 4×4 ordered
    /// dither a row is a 4-pixel pattern (packed `0xFFRRGGBB`, by `x & 3`).
    sky_pat: Vec<[u32; 4]>,
    /// Star pixels of each row: `(x, packed backdrop value)`, sorted by `x`.
    star_px: Vec<Vec<(u32, u32)>>,
    /// Unquantized star pixels of each row: `(x, Q5 RGB)`, for lit rows (avoids double-dithering).
    star_q5: Vec<Vec<(u32, [u16; 3])>>,
    luts: Vec<CurtainLut>,
    /// Band rows `[y0, y1)` of the frame the surface holds.
    prev_band: Option<(usize, usize)>,
    /// Ping-pong coarse Q5 light grids for wide screens (`iw >= HALF_RATE_MIN_W`).
    cur_grid: CoarseGrid,
    prev_grid: CoarseGrid,
    /// Reusable per-frame scratch buffers (zero heap allocations in steady state).
    rims_buf: [Vec<i32>; 3],
    veils_buf: [Vec<u16>; 3],
    rays_buf: [Vec<u16>; 3],
    fringe_w_buf: [Vec<u16>; 3],
    /// Flattened sample-diff flags for `cur_grid` vs `prev_grid` (`ny_coarse × nx`).
    diff_flags: Vec<u8>,
    row_any_diff: Vec<u8>,
    /// Flattened changed cell runs `(gx0, gx1)` per strip, indexed by `strip_run_off`.
    strip_runs: Vec<(u16, u16)>,
    strip_run_off: Vec<u32>,
    has_avx2: bool,
}

impl Default for BorealisEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl BorealisEngine {
    pub fn new() -> Self {
        #[cfg(target_arch = "x86_64")]
        let has_avx2 = std::is_x86_feature_detected!("avx2");
        #[cfg(not(target_arch = "x86_64"))]
        let has_avx2 = false;
        Self {
            size: (0, 0),
            sky_q5: Vec::new(),
            sky_pat: Vec::new(),
            star_px: Vec::new(),
            star_q5: Vec::new(),
            luts: Vec::new(),
            prev_band: None,
            cur_grid: CoarseGrid::default(),
            prev_grid: CoarseGrid::default(),
            rims_buf: [Vec::new(), Vec::new(), Vec::new()],
            veils_buf: [Vec::new(), Vec::new(), Vec::new()],
            rays_buf: [Vec::new(), Vec::new(), Vec::new()],
            fringe_w_buf: [Vec::new(), Vec::new(), Vec::new()],
            diff_flags: Vec::new(),
            row_any_diff: Vec::new(),
            strip_runs: Vec::new(),
            strip_run_off: Vec::new(),
            has_avx2,
        }
    }

    /// Forget the previous frame (the next one is full).
    pub fn invalidate(&mut self) {
        self.prev_band = None;
    }

    fn stars(w: u32, h: u32) -> Vec<SkyStar> {
        let tints = [[220.0, 232.0, 255.0], [255.0, 250.0, 240.0], [190.0, 214.0, 255.0], [255.0, 236.0, 210.0]];
        (0..STAR_COUNT)
            .map(|i| {
                let lum = 0.18 + 0.72 * rnd(i, 3).powf(2.2);
                SkyStar {
                    x: rnd(i, 1) * (w as f32 - 2.0) + 1.0,
                    // Upper 75 % of the sky, never on the very first rows.
                    y: (0.02 + 0.73 * rnd(i, 2)) * h as f32,
                    lum,
                    tint: tints[(hash32(i ^ 0x51) % 4) as usize],
                }
            })
            .collect()
    }

    /// Sky colour (float 8-bit levels) of row `y`.
    fn sky(y: usize, h: usize) -> [f32; 3] {
        let t = (y as f32 / (h.max(2) - 1) as f32).powf(1.15);
        lerp3(SKY_ZENITH, SKY_HORIZON, t)
    }

    fn ensure_size(&mut self, w: u32, h: u32) {
        if self.size == (w, h) && self.sky_pat.len() == h as usize {
            return;
        }
        self.size = (w, h);
        self.prev_band = None;
        self.luts = CURTAINS.iter().map(|c| CurtainLut::build(c, h)).collect();
        let (iw, ih) = (w as usize, h as usize);
        let to_q8 = |c: [f32; 3]| c.map(|v| (v * 256.0).round() as i32);
        let to_q5 = |c: [i32; 3]| c.map(|v| (v.max(0) >> 3) as u16);
        let pack_q8 = |c: [i32; 3], x: usize, y: usize| {
            0xFF00_0000 | (dither_q8_u8(c[0], x, y) << 16) | (dither_q8_u8(c[1], x, y) << 8) | dither_q8_u8(c[2], x, y)
        };
        let sky_q8: Vec<[i32; 3]> = (0..ih).map(|y| to_q8(Self::sky(y, ih))).collect();
        self.sky_q5 = sky_q8.iter().map(|&c| to_q5(c)).collect();
        self.sky_pat = (0..ih).map(|y| std::array::from_fn(|k| pack_q8(sky_q8[y], k, y))).collect();
        // Bilinear star splats: each star lights the 2×2 pixels around its centre.
        let mut lit: std::collections::BTreeMap<(usize, usize), [f32; 3]> = std::collections::BTreeMap::new();
        for st in Self::stars(w, h) {
            let (fx, fy) = (st.x - 0.5, st.y - 0.5);
            let (xl, yt) = (fx.floor(), fy.floor());
            let (wx, wy) = (fx - xl, fy - yt);
            for (yy, wyy) in [(yt as i64, 1.0 - wy), (yt as i64 + 1, wy)] {
                for (xx, wxx) in [(xl as i64, 1.0 - wx), (xl as i64 + 1, wx)] {
                    if (0..iw as i64).contains(&xx) && (0..ih as i64).contains(&yy) {
                        let (x, y) = (xx as usize, yy as usize);
                        let p = lit.entry((y, x)).or_insert_with(|| Self::sky(y, ih));
                        let a = (st.lum * wyy * wxx * 1.6).min(1.0);
                        for k in 0..3 {
                            p[k] += (st.tint[k] - p[k]) * a;
                        }
                    }
                }
            }
        }
        self.star_px = vec![Vec::new(); ih];
        self.star_q5 = vec![Vec::new(); ih];
        for ((y, x), c) in lit {
            let cq = to_q8(c);
            self.star_px[y].push((x as u32, pack_q8(cq, x, y)));
            self.star_q5[y].push((x as u32, to_q5(cq)));
        }
    }

    /// Fill `rims_buf` with the rim line of every curtain (Q8 rows) at sample columns
    /// `x = (gx * col_step).min(w - 1)` for `gx in 0..nx`.
    fn fill_rims(w: usize, h: usize, phase: f32, col_step: usize, nx: usize, out: &mut [Vec<i32>; 3]) {
        let tau = std::f64::consts::TAU;
        let step = tau / 1000.0;
        let turn = |rad: f64| (rad / step).round() * step;
        let (hf, ph) = (h as f64, f64::from(phase));
        let du = tau / w as f64;
        for (k, c) in CURTAINS.iter().enumerate() {
            let buf = &mut out[k];
            buf.clear();
            buf.reserve(nx);
            let da_a = du * f64::from(c.f1);
            let da_b = du * f64::from(c.f2);
            let da_f = du * 7.3 * f64::from(c.f1);
            let a0 = f64::from(c.ph) + ph * turn(f64::from(c.s1));
            let b0 = 2.0 * f64::from(c.ph) - ph * turn(f64::from(c.s2));
            let f0 = 3.0 * f64::from(c.ph) + ph * turn(0.41);
            let mut a = SinWalk::new(a0, da_a * col_step as f64);
            let mut b = SinWalk::new(b0, da_b * col_step as f64);
            let mut f = SinWalk::new(f0, da_f * col_step as f64);
            let base_q8 = f64::from(c.base) * hf * 256.0;
            let amp_q8 = f64::from(c.amp) * hf * 256.0;
            let regular = if col_step == 1 { nx } else { nx.saturating_sub(1) };
            for _ in 0..regular {
                let s = 0.62 * a.next() + 0.38 * b.next() + 0.03 * f.next();
                buf.push((base_q8 + amp_q8 * s) as i32);
            }
            if regular < nx {
                let xf = (w - 1) as f64;
                let s = 0.62 * (a0 + xf * da_a).sin() + 0.38 * (b0 + xf * da_b).sin() + 0.03 * (f0 + xf * da_f).sin();
                buf.push((base_q8 + amp_q8 * s) as i32);
            }
        }
    }

    #[cfg(test)]
    fn rims(w: usize, h: usize, phase: f32) -> [Vec<i32>; 3] {
        let mut out = [Vec::new(), Vec::new(), Vec::new()];
        Self::fill_rims(w, h, phase, 1, w, &mut out);
        out
    }

    /// Fill `veil_out` and `ray_out` (Q10 `u16`, `0..=DRAPE_MAX`), `len` entries from `x = 0`,
    /// returning the active column range `(x_start, x_end)` where `env > 0`.
    /// When `drape_step > 1` (power of two, e.g. 4 on 4K), evaluates every `drape_step`-th column
    /// and linearly fills the intermediate entries (drape wavelengths are ≥ 72 px at 4K).
    #[allow(clippy::too_many_arguments)]
    fn fill_drapes(
        c: &Curtain,
        w: usize,
        h: usize,
        len: usize,
        phase: f32,
        drape_step: usize,
        veil_out: &mut Vec<u16>,
        ray_out: &mut Vec<u16>,
    ) -> (usize, usize) {
        veil_out.clear();
        veil_out.resize(len, 0);
        ray_out.clear();
        ray_out.resize(len, 0);
        let x_start = ((c.x0 * w as f32).floor() as i32).max(0) as usize;
        let x_end = ((c.x1 * w as f32).ceil() as usize + 1).min(len);
        if x_start >= x_end {
            return (0, 0);
        }
        // Align start down to a multiple of `drape_step` so linear fill covers the leading edge cleanly.
        let xs = x_start & !(drape_step - 1);
        let tau = std::f64::consts::TAU;
        let step_rad = tau / 1000.0;
        let turn = |rad: f64| (rad / step_rad).round() * step_rad;
        let (hf, ph, cph) = (h as f64, f64::from(phase), f64::from(c.ph));
        let ds = drape_step as f64;
        let xsf = xs as f64;

        let da1 = tau / (0.0333 * hf);
        let da2 = tau / (0.0527 * hf);
        let da3 = tau / (0.0831 * hf);
        let da4 = tau / (0.21 * hf);
        let dab = tau / (0.43 * hf);
        let daf = tau * 1.7 / w as f64;

        let mut s1 = SinWalk::new(ph * turn(3.1) + cph + xsf * da1, da1 * ds);
        let mut s2 = SinWalk::new(-ph * turn(2.3) + 1.3 * cph + xsf * da2, da2 * ds);
        let mut s3 = SinWalk::new(ph * turn(1.7) + 0.7 * cph + xsf * da3, da3 * ds);
        let mut s4 = SinWalk::new(-ph * turn(0.9) + xsf * da4, da4 * ds);
        let mut sb = SinWalk::new(ph * turn(0.5) + 2.0 * cph + xsf * dab, dab * ds);
        let mut sf = SinWalk::new(ph * turn(0.31) + cph + xsf * daf, daf * ds);

        let salt = (c.ph * 1000.0) as u32;
        let mut n0 = Noise1Walk::new((xsf / hf) / 0.40 + ph * (75.0 / 1000.0), ds / (hf * 0.40), 75, salt);
        let mut n1 = Noise1Walk::new((xsf / hf) / 0.17 + ph * (-265.0 / 1000.0) + 7.3, ds / (hf * 0.17), 265, salt ^ 0x2545);
        let mut n2 = Noise1Walk::new((xsf / hf) / 0.075 + ph * (933.0 / 1000.0) + 14.6, ds / (hf * 0.075), 933, salt ^ (2 * 0x2545));

        let inv_w = 1.0f32 / w as f32;
        let gain_scale = c.gain * 1.55 * 1024.0;
        let mut x = xs;
        let mut last_x = xs;
        while x < x_end {
            let n = |v: f64| (0.5 + 0.5 * v) as f32;
            let (r1, r2, r3, r4) = (n(s1.next()), n(s2.next()), n(s3.next()), n(s4.next()));
            let (bundle, fo) = (n(sb.next()), n(sf.next()));
            let fbm = 0.55 * n0.next() + 0.30 * n1.next() + 0.15 * n2.next();
            let u = x as f32 * inv_w;
            let env = smoothstep(c.x0, c.x0 + 0.16, u) * (1.0 - smoothstep(c.x1 - 0.16, c.x1, u));
            if env > 0.0 {
                let billow = 0.28 + 0.72 * smoothstep(0.18, 0.86, fbm);
                let fine = 0.30 * r1 * r1 + 0.28 * r2 * r2 + 0.24 * r3 + 0.18 * r4;
                let ray = 0.72 + 0.36 * fine * (0.55 + 0.45 * bundle);
                let fold = 0.5 + 0.5 * fo * fo.sqrt();
                let base = env * fold * billow * gain_scale;
                veil_out[x] = (base as i32).clamp(0, DRAPE_MAX) as u16;
                ray_out[x] = ((base * ray) as i32).clamp(0, DRAPE_MAX) as u16;
            }
            last_x = x;
            x += drape_step;
        }
        if drape_step == 4 && last_x > xs {
            let mut p = xs;
            while p + 4 <= last_x {
                let (v0, v1) = (u32::from(veil_out[p]), u32::from(veil_out[p + 4]));
                veil_out[p + 1] = ((3 * v0 + v1 + 2) >> 2) as u16;
                veil_out[p + 2] = ((v0 + v1 + 1) >> 1) as u16;
                veil_out[p + 3] = ((v0 + 3 * v1 + 2) >> 2) as u16;
                let (r0, r1) = (u32::from(ray_out[p]), u32::from(ray_out[p + 4]));
                ray_out[p + 1] = ((3 * r0 + r1 + 2) >> 2) as u16;
                ray_out[p + 2] = ((r0 + r1 + 1) >> 1) as u16;
                ray_out[p + 3] = ((r0 + 3 * r1 + 2) >> 2) as u16;
                p += 4;
            }
            // Tail between `last_x` and `x_end` (< 4 entries): copy last sample.
            for t in (last_x + 1)..x_end {
                veil_out[t] = veil_out[last_x];
                ray_out[t] = ray_out[last_x];
            }
        }
        (xs, x_end)
    }

    #[cfg(test)]
    fn drapes(c: &Curtain, w: usize, h: usize, len: usize, phase: f32) -> (Vec<i32>, Vec<i32>) {
        let (mut v, mut r) = (Vec::new(), Vec::new());
        Self::fill_drapes(c, w, h, len, phase, 1, &mut v, &mut r);
        (v.into_iter().map(i32::from).collect(), r.into_iter().map(i32::from).collect())
    }

    /// Render a frame; with `incremental` only the rows of the previous ∪ current curtain band are
    /// redrawn (`LiveDirty::Band`), otherwise the whole frame (`Full`).
    pub fn render_bgra_dirty(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32, incremental: bool) -> LiveDirty {
        let (iw, ih) = (w as usize, h as usize);
        if iw == 0 || ih == 0 || dst.len() < iw * ih * 4 {
            return LiveDirty::Full;
        }
        self.ensure_size(w, h);
        let coarse = iw >= HALF_RATE_MIN_W;
        let col_step = if coarse { COL_STEP } else { 1 };
        let drape_step = if coarse { DRAPE_STEP } else { 1 };
        let full_cells = if coarse { iw / COL_STEP } else { iw };
        let num_cells = if coarse { iw.div_ceil(COL_STEP) } else { iw };
        let nx = if coarse { num_cells + 1 } else { iw };

        Self::fill_rims(iw, ih, phase, col_step, nx, &mut self.rims_buf);
        // The tallest lean of a ray is 0.14 × the tallest crown.
        let lean_max = ((self.luts.iter().map(|l| -l.lo_q8).max().unwrap_or(0) as i64 * i64::from(TILT_Q16)) >> 16) as usize + 2;
        let ray_len = iw + lean_max;

        let mut c_gx_ranges = [(0usize, 0usize); 3];
        let mut curtain_y_lo = [i32::MAX; 3];
        let mut curtain_y_hi = [i32::MIN; 3];
        let mut min_y = i32::MAX;
        let mut max_y = i32::MIN;
        for k in 0..3 {
            let (dx0, dx1) = Self::fill_drapes(
                &CURTAINS[k],
                iw,
                ih,
                ray_len,
                phase,
                drape_step,
                &mut self.veils_buf[k],
                &mut self.rays_buf[k],
            );
            // Rim-level brightness of each sampled column drives the N₂ fringe (only brightest folds).
            let fw = &mut self.fringe_w_buf[k];
            fw.clear();
            fw.reserve(nx);
            let veil = &self.veils_buf[k];
            for gx in 0..nx {
                let x = (gx * col_step).min(iw - 1);
                let a = i32::from(veil[x]);
                let v = if a > 640 { (((a - 640) * 1024) / 384).min(1024) as u16 } else { 0 };
                fw.push(v);
            }
            if dx0 < dx1 {
                let gx0 = dx0.saturating_sub(lean_max) / col_step;
                let gx1 = (dx1.div_ceil(col_step) + 1).min(nx);
                c_gx_ranges[k] = (gx0, gx1);
                let (lo, hi) = self.rims_buf[k][gx0..gx1]
                    .iter()
                    .fold((i32::MAX, i32::MIN), |(a, b), &v| (a.min(v), b.max(v)));
                let lut = &self.luts[k];
                if lut.active_lo_q8 <= lut.active_hi_q8 {
                    curtain_y_lo[k] = lo + lut.active_lo_q8;
                    curtain_y_hi[k] = hi + lut.active_hi_q8;
                    min_y = min_y.min(curtain_y_lo[k] >> 8);
                    max_y = max_y.max((curtain_y_hi[k] >> 8) + 2);
                }
            }
        }

        let cur = {
            let a = min_y.max(0) as usize;
            let b = (max_y.max(0) as usize).min(ih);
            if a < b { (a, b) } else { (0, 0) }
        };

        let full = !incremental || self.prev_band.is_none();
        if coarse {
            return self.render_coarse(
                dst,
                iw,
                ih,
                nx,
                num_cells,
                full_cells,
                &c_gx_ranges,
                &curtain_y_lo,
                &curtain_y_hi,
                cur,
                full,
            );
        }

        let prev = self.prev_band.unwrap_or((0, 0));
        let mut spans: Vec<(usize, usize, bool)> = Vec::new();
        let mut push = |a: usize, b: usize, band: bool| {
            if a < b {
                spans.push((a, b, band));
            }
        };
        if full {
            push(0, cur.0, false);
            push(cur.1, ih, false);
        } else {
            push(prev.0, prev.1.min(cur.0).max(prev.0), false);
            push(prev.0.max(cur.1), prev.1, false);
        }
        let pool = live_pool();
        let band_rows = cur.1 - cur.0;
        let parts = if band_rows == 0 {
            0
        } else if ih < 256 {
            1
        } else {
            pool.workers().min(band_rows.div_ceil(64)).max(1)
        };
        if parts > 0 {
            let per = band_rows.div_ceil(parts);
            let mut y = cur.0;
            while y < cur.1 {
                let e = (y + per).min(cur.1);
                push(y, e, true);
                y = e;
            }
        }
        spans.sort_unstable_by_key(|s| s.0);
        let kinds: Vec<bool> = spans.iter().map(|s| s.2).collect();
        let ranges: Vec<(usize, usize)> = spans.iter().map(|s| (s.0, s.1)).collect();

        let stride = iw * 4;
        let (sky_q5, sky_pat, star_px, star_q5) = (&self.sky_q5, &self.sky_pat, &self.star_px, &self.star_q5);
        let luts = &self.luts;
        let rims = &self.rims_buf;
        let veils = &self.veils_buf;
        let rays = &self.rays_buf;
        let fringe_w = &self.fringe_w_buf;
        let has_avx2 = self.has_avx2;
        let jobs = split_rows(&mut dst[..ih * stride], stride, &ranges);

        let acc_row = |y: usize, out: &mut CoarseRow, acc_r: &mut Vec<i32>, acc_g: &mut Vec<i32>, acc_b: &mut Vec<i32>| {
            let yq = ((y as i32) << 8) + 128;
            out.ensure(iw);
            out.clear_active();
            if acc_r.len() < iw {
                acc_r.resize(iw, 0);
                acc_g.resize(iw, 0);
                acc_b.resize(iw, 0);
            }
            let mut row_lo = iw;
            let mut row_hi = 0usize;
            for k in 0..3 {
                if yq < curtain_y_lo[k] || yq > curtain_y_hi[k] {
                    continue;
                }
                let (gx0, gx1) = c_gx_ranges[k];
                if gx0 >= gx1 {
                    continue;
                }
                let lut = &luts[k];
                let rim = &rims[k];
                let veil = &veils[k];
                let ray = &rays[k];
                let fw_arr = &fringe_w[k];
                let (alo, ahi, lo_q8) = (lut.active_lo_q8, lut.active_hi_q8, lut.lo_q8);
                let (f_lo, f_hi) = (lut.fringe_lo, lut.fringe_hi);
                for x in gx0..gx1 {
                    let dq = yq - rim[x];
                    if dq < alo || dq > ahi {
                        continue;
                    }
                    let idx = ((dq - lo_q8) >> 6) as usize;
                    let (lr, lv) = if dq < 0 {
                        let nd = -dq;
                        (((nd * TILT_Q16) >> 16) as usize, ((nd * VEIL_TILT_Q16) >> 16) as usize)
                    } else {
                        (0, 0)
                    };
                    let a = i32::from(veil[x + lv]);
                    let ar = i32::from(ray[x + lr]);
                    if (a | ar) == 0 {
                        continue;
                    }
                    let vr = &lut.vr[idx];
                    acc_r[x] += a * i32::from(vr[0]) + ar * i32::from(vr[3]);
                    acc_g[x] += a * i32::from(vr[1]) + ar * i32::from(vr[4]);
                    acc_b[x] += a * i32::from(vr[2]) + ar * i32::from(vr[5]);
                    if idx >= f_lo && idx < f_hi {
                        let fw = i32::from(fw_arr[x]);
                        if fw > 0 {
                            let f = &lut.fringe[idx];
                            let af = (a * fw) >> 10;
                            acc_r[x] += af * i32::from(f[0]);
                            acc_g[x] += af * i32::from(f[1]);
                            acc_b[x] += af * i32::from(f[2]);
                        }
                    }
                    if x < row_lo {
                        row_lo = x;
                    }
                    if x + 1 > row_hi {
                        row_hi = x + 1;
                    }
                }
            }
            if row_lo < row_hi {
                let mut nz_lo = row_hi;
                let mut nz_hi = row_lo;
                for x in row_lo..row_hi {
                    let rv = ((acc_r[x] + 4096) >> 13).clamp(0, 16384) as u16;
                    let gv = ((acc_g[x] + 4096) >> 13).clamp(0, 16384) as u16;
                    let bv = ((acc_b[x] + 4096) >> 13).clamp(0, 16384) as u16;
                    acc_r[x] = 0;
                    acc_g[x] = 0;
                    acc_b[x] = 0;
                    out.r[x] = rv;
                    out.g[x] = gv;
                    out.b[x] = bv;
                    if (rv | gv | bv) != 0 {
                        if x < nz_lo {
                            nz_lo = x;
                        }
                        nz_hi = x + 1;
                    }
                }
                if nz_lo < nz_hi {
                    out.lo = nz_lo;
                    out.hi = nz_hi;
                }
            }
        };

        let job = |i: usize| {
            let mut g = lock(&jobs[i]);
            let (y0, _, ref mut chunk) = *g;
            let is_band = kinds[i];
            let mut scratch = Vec::new();
            let mut light = CoarseRow::default();
            let (mut acc_r, mut acc_g, mut acc_b) = (Vec::new(), Vec::new(), Vec::new());
            for (dy, row) in chunk.chunks_exact_mut(stride).enumerate() {
                let y = y0 + dy;
                let (pat, stars) = (&sky_pat[y], &star_px[y][..]);
                if !is_band {
                    with_row_px(row, &mut scratch, |out| fill_bg_range(out, 0, iw, pat, stars));
                    continue;
                }
                acc_row(y, &mut light, &mut acc_r, &mut acc_g, &mut acc_b);
                let (x_lo, x_hi) = if light.lo < light.hi { (light.lo, light.hi.min(iw)) } else { (0, 0) };
                let sq = sky_q5[y];
                let dith = BAYER4_Q5_BIAS[y & 3];
                let st_q5 = &star_q5[y][..];
                with_row_px(row, &mut scratch, |out| {
                    // LiveDirty::Band contracts that every pixel in `[y0, y1)` is freshly painted
                    // so the caller's icon overlay pass never double-blends over untouched sky.
                    fill_bg_range(out, 0, x_lo, pat, stars);
                    fill_bg_range(out, x_hi, iw, pat, stars);
                    if x_lo < x_hi {
                        #[cfg(target_arch = "x86_64")]
                        if has_avx2 {
                            unsafe {
                                composite_step1_avx2(out, &light.r, &light.g, &light.b, x_lo, x_hi, sq, dith);
                            }
                        } else {
                            for x in x_lo..x_hi {
                                out[x] = pack_q5_px(sq, [light.r[x], light.g[x], light.b[x]], dith[x & 3]);
                            }
                        }
                        #[cfg(not(target_arch = "x86_64"))]
                        for x in x_lo..x_hi {
                            out[x] = pack_q5_px(sq, [light.r[x], light.g[x], light.b[x]], dith[x & 3]);
                        }
                        for &(sx, base) in st_q5 {
                            let x = sx as usize;
                            if x >= x_hi {
                                break;
                            }
                            if x >= x_lo {
                                out[x] = pack_q5_px(base, [light.r[x], light.g[x], light.b[x]], dith[x & 3]);
                            }
                        }
                    }
                });
            }
        };
        if jobs.len() <= 1 || ih < 256 {
            (0..jobs.len()).for_each(job);
        } else {
            pool.run(jobs.len(), &job);
        }
        drop(jobs);
        self.prev_band = Some(cur);
        if full {
            LiveDirty::Full
        } else {
            let (a, b) = match (prev.1 > prev.0, cur.1 > cur.0) {
                (true, true) => (prev.0.min(cur.0), prev.1.max(cur.1)),
                (false, true) => cur,
                _ => prev,
            };
            LiveDirty::Band { y0: a as u32, y1: b as u32 }
        }
    }

    /// Two-stage coarse-grid renderer for wide screens (`iw >= HALF_RATE_MIN_W`):
    /// 1. Evaluates the `nx × ny_coarse` Q7 light grid (~47k points at 4K -> ~0.25 ms).
    /// 2. Diffs exact Q7 (1/128 LSB) cell corners against `prev_grid` to skip every bit-identical
    ///    16×8 tile, then fuses bilinear upsample + sky + Bayer4 dither + BGRA pack via AVX2.
    #[allow(clippy::too_many_arguments)]
    fn render_coarse(
        &mut self,
        dst: &mut [u8],
        iw: usize,
        ih: usize,
        nx: usize,
        num_cells: usize,
        full_cells: usize,
        c_gx_ranges: &[(usize, usize); 3],
        curtain_y_lo: &[i32; 3],
        curtain_y_hi: &[i32; 3],
        cur: (usize, usize),
        full: bool,
    ) -> LiveDirty {
        let num_strips = ih.div_ceil(ROW_STEP);
        let ny_coarse = num_strips + 1;
        self.cur_grid.ensure(nx, ny_coarse);
        self.prev_grid.ensure(nx, ny_coarse);
        self.cur_grid.clear_active();

        // Stage 1: Populate active coarse rows `[gy_lo..=gy_hi]` in `self.cur_grid`.
        if cur.1 > cur.0 {
            let gy_lo = cur.0 / ROW_STEP;
            let gy_hi = ((cur.1 - 1) / ROW_STEP + 1).min(ny_coarse - 1);
            let mut acc_stack = [[0i32; 512]; 3];
            let mut acc_heap: [Vec<i32>; 3] = [Vec::new(), Vec::new(), Vec::new()];
            let (acc_r, acc_g, acc_b): (&mut [i32], &mut [i32], &mut [i32]) = if nx <= 512 {
                let [r, g, b] = &mut acc_stack;
                (&mut r[..nx], &mut g[..nx], &mut b[..nx])
            } else {
                for v in &mut acc_heap {
                    v.resize(nx, 0);
                }
                let [r, g, b] = &mut acc_heap;
                (&mut r[..nx], &mut g[..nx], &mut b[..nx])
            };
            for gy in gy_lo..=gy_hi {
                let y = (gy * ROW_STEP).min(ih - 1);
                let yq = ((y as i32) << 8) + 128;
                let mut row_lo = nx;
                let mut row_hi = 0usize;
                for k in 0..3 {
                    if yq < curtain_y_lo[k] || yq > curtain_y_hi[k] {
                        continue;
                    }
                    let (gx0, gx1) = c_gx_ranges[k];
                    if gx0 >= gx1 {
                        continue;
                    }
                    let lut = &self.luts[k];
                    let rim = &self.rims_buf[k];
                    let veil = &self.veils_buf[k];
                    let ray = &self.rays_buf[k];
                    let fw_arr = &self.fringe_w_buf[k];
                    let (alo, ahi, lo_q8) = (lut.active_lo_q8, lut.active_hi_q8, lut.lo_q8);
                    let (f_lo, f_hi) = (lut.fringe_lo, lut.fringe_hi);
                    row_lo = row_lo.min(gx0);
                    row_hi = row_hi.max(gx1);
                    for gx in gx0..gx1 {
                        let dq = yq - rim[gx];
                        if dq < alo || dq > ahi {
                            continue;
                        }
                        let idx = ((dq - lo_q8) >> 6) as usize;
                        let x = if gx < num_cells { gx * COL_STEP } else { iw - 1 };
                        let (lr, lv) = if dq < 0 {
                            let nd = -dq;
                            (((nd * TILT_Q16) >> 16) as usize, ((nd * VEIL_TILT_Q16) >> 16) as usize)
                        } else {
                            (0, 0)
                        };
                        let a = i32::from(veil[x + lv]);
                        let ar = i32::from(ray[x + lr]);
                        if (a | ar) == 0 {
                            continue;
                        }
                        let vr = &lut.vr[idx];
                        acc_r[gx] += a * i32::from(vr[0]) + ar * i32::from(vr[3]);
                        acc_g[gx] += a * i32::from(vr[1]) + ar * i32::from(vr[4]);
                        acc_b[gx] += a * i32::from(vr[2]) + ar * i32::from(vr[5]);
                        if idx >= f_lo && idx < f_hi {
                            let fw = i32::from(fw_arr[gx]);
                            if fw > 0 {
                                let f = &lut.fringe[idx];
                                let af = (a * fw) >> 10;
                                acc_r[gx] += af * i32::from(f[0]);
                                acc_g[gx] += af * i32::from(f[1]);
                                acc_b[gx] += af * i32::from(f[2]);
                            }
                        }
                    }
                }
                if row_lo < row_hi {
                    let base = gy * nx;
                    for gx in row_lo..row_hi {
                        self.cur_grid.r[base + gx] = ((acc_r[gx] + 4096) >> 13).clamp(0, 16384) as u16;
                        self.cur_grid.g[base + gx] = ((acc_g[gx] + 4096) >> 13).clamp(0, 16384) as u16;
                        self.cur_grid.b[base + gx] = ((acc_b[gx] + 4096) >> 13).clamp(0, 16384) as u16;
                        acc_r[gx] = 0;
                        acc_g[gx] = 0;
                        acc_b[gx] = 0;
                    }
                }
            }
            self.cur_grid.gy_lo = gy_lo;
            self.cur_grid.gy_hi = gy_hi + 1;
        }

        // Stage 1b: Build per-strip cell runs to render (exact Q7 4-corner diff on incremental frames).
        self.strip_runs.clear();
        self.strip_run_off.clear();
        self.strip_run_off.resize(num_strips + 1, 0);
        let mut total_cells = 0usize;
        let mut dirty_s_lo = num_strips;
        let mut dirty_s_hi = 0usize;

        if full {
            dirty_s_lo = 0;
            dirty_s_hi = num_strips;
            for gy in 0..num_strips {
                self.strip_run_off[gy] = self.strip_runs.len() as u32;
                let has_light = gy < self.cur_grid.gy_hi && (gy + 1) >= self.cur_grid.gy_lo;
                if has_light {
                    let (ar, ag, ab) = (self.cur_grid.row_r(gy), self.cur_grid.row_g(gy), self.cur_grid.row_b(gy));
                    let (br, bg, bb) = (self.cur_grid.row_r(gy + 1), self.cur_grid.row_g(gy + 1), self.cur_grid.row_b(gy + 1));
                    let mut lo = nx;
                    let mut hi = 0usize;
                    for gx in 0..nx {
                        if (ar[gx] | ag[gx] | ab[gx] | br[gx] | bg[gx] | bb[gx]) != 0 {
                            if lo == nx {
                                lo = gx;
                            }
                            hi = gx + 1;
                        }
                    }
                    if lo < hi {
                        let c0 = lo.saturating_sub(1);
                        let c1 = hi.min(num_cells);
                        self.strip_runs.push((c0 as u16, c1 as u16));
                        total_cells += c1 - c0;
                    }
                }
            }
            self.strip_run_off[num_strips] = self.strip_runs.len() as u32;
        } else {
            let u_lo = match (self.cur_grid.gy_lo < self.cur_grid.gy_hi, self.prev_grid.gy_lo < self.prev_grid.gy_hi) {
                (true, true) => self.cur_grid.gy_lo.min(self.prev_grid.gy_lo),
                (true, false) => self.cur_grid.gy_lo,
                (false, true) => self.prev_grid.gy_lo,
                (false, false) => ny_coarse,
            };
            let u_hi = self.cur_grid.gy_hi.max(self.prev_grid.gy_hi).min(ny_coarse);
            let s_lo = u_lo.saturating_sub(1);
            let s_hi = u_hi.min(num_strips);
            if s_lo < s_hi {
                let g_end = (s_hi + 1).min(ny_coarse);
                self.diff_flags.resize(ny_coarse * nx, 0);
                self.row_any_diff.resize(ny_coarse, 0);
                for gy in s_lo..g_end {
                    let o = gy * nx;
                    let cr = &self.cur_grid.r[o..o + nx];
                    let cg = &self.cur_grid.g[o..o + nx];
                    let cb = &self.cur_grid.b[o..o + nx];
                    let pr = &self.prev_grid.r[o..o + nx];
                    let pg = &self.prev_grid.g[o..o + nx];
                    let pb = &self.prev_grid.b[o..o + nx];
                    let df = &mut self.diff_flags[o..o + nx];
                    let mut any = 0u8;
                    for gx in 0..nx {
                        let d = u8::from(cr[gx] != pr[gx] || cg[gx] != pg[gx] || cb[gx] != pb[gx]);
                        df[gx] = d;
                        any |= d;
                    }
                    self.row_any_diff[gy] = any;
                }
                for gy in s_lo..s_hi {
                    self.strip_run_off[gy] = self.strip_runs.len() as u32;
                    if (self.row_any_diff[gy] | self.row_any_diff[gy + 1]) == 0 {
                        continue;
                    }
                    let d0 = &self.diff_flags[gy * nx..(gy + 1) * nx];
                    let d1 = &self.diff_flags[(gy + 1) * nx..(gy + 2) * nx];
                    let run_base = self.strip_runs.len();
                    let mut gx = 0usize;
                    while gx < num_cells {
                        if (d0[gx] | d0[gx + 1] | d1[gx] | d1[gx + 1]) == 0 {
                            gx += 1;
                            continue;
                        }
                        let start = gx;
                        gx += 1;
                        while gx < num_cells && (d0[gx] | d0[gx + 1] | d1[gx] | d1[gx + 1]) != 0 {
                            gx += 1;
                        }
                        // Bridge 1-cell (16 px) gaps to reduce DirtyRect fragmentation & improve streaming writes.
                        if self.strip_runs.len() > run_base {
                            let prev_run = self.strip_runs.last_mut().unwrap();
                            if start <= usize::from(prev_run.1) + 1 {
                                total_cells += gx - usize::from(prev_run.1);
                                prev_run.1 = gx as u16;
                                dirty_s_hi = gy + 1;
                                continue;
                            }
                        }
                        self.strip_runs.push((start as u16, gx as u16));
                        total_cells += gx - start;
                        if gy < dirty_s_lo {
                            dirty_s_lo = gy;
                        }
                        dirty_s_hi = gy + 1;
                    }
                }
                for gy in s_hi..=num_strips {
                    self.strip_run_off[gy] = self.strip_runs.len() as u32;
                }
            }
        }

        // Stage 2: Composite changed tiles (or full screen on `full`).
        let stride = iw * 4;
        if dirty_s_lo < dirty_s_hi {
            let (sky_q5, sky_pat, star_px, star_q5) = (&self.sky_q5, &self.sky_pat, &self.star_px, &self.star_q5);
            let cur_grid = &self.cur_grid;
            let strip_runs = &self.strip_runs;
            let strip_run_off = &self.strip_run_off;
            let has_avx2 = self.has_avx2;

            let render_strip_range = |s0: usize, s1: usize, chunk: &mut [u8], scratch: &mut Vec<u32>| {
                let y_base = s0 * ROW_STEP;
                for gy in s0..s1 {
                    let ya = gy * ROW_STEP;
                    let yb = (ya + ROW_STEP).min(ih);
                    let r_start = strip_run_off[gy] as usize;
                    let r_end = strip_run_off[gy + 1] as usize;
                    if !full && r_start == r_end {
                        continue;
                    }
                    let (ar, ag, ab) = (cur_grid.row_r(gy), cur_grid.row_g(gy), cur_grid.row_b(gy));
                    let (br, bg, bb) = (cur_grid.row_r(gy + 1), cur_grid.row_g(gy + 1), cur_grid.row_b(gy + 1));
                    let partial_strip = ya + ROW_STEP > ih;
                    let vspan = (ih - 1 - ya).max(1);
                    for y in ya..yb {
                        let row_off = (y - y_base) * stride;
                        let row = &mut chunk[row_off..row_off + stride];
                        let (pat, stars) = (&sky_pat[y], &star_px[y][..]);
                        if full && r_start == r_end {
                            with_row_px(row, scratch, |out| fill_bg_range(out, 0, iw, pat, stars));
                            continue;
                        }
                        let wb = if !partial_strip {
                            (y - ya) as u32
                        } else {
                            (((y - ya) * ROW_STEP) / vspan).min(ROW_STEP) as u32
                        };
                        let wa = ROW_STEP as u32 - wb;
                        let sq = sky_q5[y];
                        let dith = BAYER4_Q5_BIAS[y & 3];
                        let st_q5 = &star_q5[y][..];
                        with_row_px(row, scratch, |out| {
                            if full {
                                let (c0, c1) = strip_runs[r_start];
                                fill_bg_range(out, 0, (usize::from(c0) * COL_STEP).min(iw), pat, stars);
                                fill_bg_range(out, (usize::from(c1) * COL_STEP).min(iw), iw, pat, stars);
                            }
                            let runs = &strip_runs[r_start..r_end];
                            #[cfg(target_arch = "x86_64")]
                            if has_avx2 {
                                unsafe {
                                    composite_runs_step16_avx2(out, ar, ag, ab, br, bg, bb, wa, wb, runs, full_cells, sq, dith, pat);
                                }
                            } else {
                                for &(r0_u, r1_u) in runs {
                                    let (r0, r1) = (usize::from(r0_u), usize::from(r1_u).min(full_cells));
                                    if r0 < r1 {
                                        composite_run_step16_scalar(out, ar, ag, ab, br, bg, bb, wa, wb, r0, r1, sq, dith, pat);
                                    }
                                }
                            }
                            #[cfg(not(target_arch = "x86_64"))]
                            {
                                let _ = has_avx2;
                                for &(r0_u, r1_u) in runs {
                                    let (r0, r1) = (usize::from(r0_u), usize::from(r1_u).min(full_cells));
                                    if r0 < r1 {
                                        composite_run_step16_scalar(out, ar, ag, ab, br, bg, bb, wa, wb, r0, r1, sq, dith, pat);
                                    }
                                }
                            }
                            // Tail cell when `iw` is not a multiple of `COL_STEP`.
                            if num_cells > full_cells {
                                if let Some(&(_, last_r1)) = runs.last() {
                                    if usize::from(last_r1) > full_cells {
                                        let gx = full_cells;
                                        let base_x = gx * COL_STEP;
                                        const SH: u32 = ROW_STEP.trailing_zeros();
                                        const HALF: u32 = 1u32 << (SH - 1);
                                        let ly = |a: u16, b: u16| -> u16 {
                                            if wb == 0 { a } else { ((u32::from(a) * wa + u32::from(b) * wb + HALF) >> SH) as u16 }
                                        };
                                        let (lr0, lr1) = (ly(ar[gx], br[gx]), ly(ar[gx + 1], br[gx + 1]));
                                        let (lg0, lg1) = (ly(ag[gx], bg[gx]), ly(ag[gx + 1], bg[gx + 1]));
                                        let (lb0, lb1) = (ly(ab[gx], bb[gx]), ly(ab[gx + 1], bb[gx + 1]));
                                        let span = (iw - base_x).max(1) as i32;
                                        for k in 0..(iw - base_x) {
                                            let rv = (i32::from(lr0) + ((i32::from(lr1) - i32::from(lr0)) * k as i32) / span) as u16;
                                            let gv = (i32::from(lg0) + ((i32::from(lg1) - i32::from(lg0)) * k as i32) / span) as u16;
                                            let bv = (i32::from(lb0) + ((i32::from(lb1) - i32::from(lb0)) * k as i32) / span) as u16;
                                            out[base_x + k] = pack_q5_px(sq, [rv, gv, bv], dith[(base_x + k) & 3]);
                                        }
                                    }
                                }
                            }
                            // Re-apply native-resolution stars once per row for stars inside any changed run.
                            if !st_q5.is_empty() {
                                const SH: u32 = ROW_STEP.trailing_zeros();
                                const HALF: u32 = 1u32 << (SH - 1);
                                let ly = |a: u16, b: u16| -> u16 {
                                    if wb == 0 { a } else { ((u32::from(a) * wa + u32::from(b) * wb + HALF) >> SH) as u16 }
                                };
                                let mut ri = 0usize;
                                for &(sx, base) in st_q5 {
                                    let x = sx as usize;
                                    let gx = x / COL_STEP;
                                    while ri < runs.len() && gx >= usize::from(runs[ri].1) {
                                        ri += 1;
                                    }
                                    if ri >= runs.len() {
                                        break;
                                    }
                                    if gx >= usize::from(runs[ri].0) {
                                        let k = (x - gx * COL_STEP) as i32;
                                        let (lr0, lr1) = (ly(ar[gx], br[gx]), ly(ar[gx + 1], br[gx + 1]));
                                        let (lg0, lg1) = (ly(ag[gx], bg[gx]), ly(ag[gx + 1], bg[gx + 1]));
                                        let (lb0, lb1) = (ly(ab[gx], bb[gx]), ly(ab[gx + 1], bb[gx + 1]));
                                        let rv = (i32::from(lr0) + (((i32::from(lr1) - i32::from(lr0)) * k + 8) >> 4)) as u16;
                                        let gv = (i32::from(lg0) + (((i32::from(lg1) - i32::from(lg0)) * k + 8) >> 4)) as u16;
                                        let bv = (i32::from(lb0) + (((i32::from(lb1) - i32::from(lb0)) * k + 8) >> 4)) as u16;
                                        out[x] = pack_q5_px(base, [rv, gv, bv], dith[x & 3]);
                                    }
                                }
                            }
                        });
                    }
                }
            };

            let pool = live_pool();
            let active_strips = dirty_s_hi - dirty_s_lo;
            // On incremental frames, staying on the calling thread eliminates 7-worker futex
            // wakeups & L3 cache-line bouncing while still finishing well under 2 ms at 4K 144 Hz.
            let use_single = (!full && total_cells <= 36000) || active_strips <= 4 || pool.workers() <= 1;
            if use_single {
                let y0 = dirty_s_lo * ROW_STEP;
                let y1 = (dirty_s_hi * ROW_STEP).min(ih);
                let mut scratch = Vec::new();
                render_strip_range(dirty_s_lo, dirty_s_hi, &mut dst[y0 * stride..y1 * stride], &mut scratch);
            } else {
                let parts = pool.workers().min(active_strips.div_ceil(4)).max(1);
                let mut job_ranges: Vec<(usize, usize)> = Vec::with_capacity(parts);
                let per = active_strips.div_ceil(parts);
                let mut s = dirty_s_lo;
                while s < dirty_s_hi {
                    let e = (s + per).min(dirty_s_hi);
                    job_ranges.push((s, e));
                    s = e;
                }
                let mut jobs: Vec<Mutex<(usize, usize, &mut [u8])>> = Vec::with_capacity(job_ranges.len());
                let mut rest = &mut dst[..ih * stride];
                let mut at_y = 0usize;
                for &(s0, s1) in &job_ranges {
                    let y0 = s0 * ROW_STEP;
                    let y1 = (s1 * ROW_STEP).min(ih);
                    let (_, tail) = std::mem::take(&mut rest).split_at_mut((y0 - at_y) * stride);
                    let (chunk, tail) = tail.split_at_mut((y1 - y0) * stride);
                    rest = tail;
                    at_y = y1;
                    jobs.push(Mutex::new((s0, s1, chunk)));
                }
                let run_job = |i: usize| {
                    let mut g = lock(&jobs[i]);
                    let (s0, s1, ref mut chunk) = *g;
                    let mut scratch = Vec::new();
                    render_strip_range(s0, s1, chunk, &mut scratch);
                };
                pool.run(jobs.len(), &run_job);
                drop(jobs);
            }
        }

        std::mem::swap(&mut self.cur_grid, &mut self.prev_grid);
        self.prev_band = Some(cur);
        if full {
            LiveDirty::Full
        } else if dirty_s_lo < dirty_s_hi {
            // Emit exact pairwise-disjoint DirtyRects matching every freshly rendered run so both
            // desktop icon overlay re-compositing and XShmPutImage touch ONLY the changed regions.
            let mut rects = Vec::with_capacity(self.strip_runs.len());
            for gy in dirty_s_lo..dirty_s_hi {
                let r_start = self.strip_run_off[gy] as usize;
                let r_end = self.strip_run_off[gy + 1] as usize;
                if r_start == r_end {
                    continue;
                }
                let y0 = (gy * ROW_STEP) as i32;
                let y1 = ((gy + 1) * ROW_STEP).min(ih) as i32;
                for &(r0, r1) in &self.strip_runs[r_start..r_end] {
                    rects.push(DirtyRect {
                        x0: (usize::from(r0) * COL_STEP) as i32,
                        y0,
                        x1: (usize::from(r1) * COL_STEP).min(iw) as i32,
                        y1,
                    });
                }
            }
            LiveDirty::Rects(rects)
        } else {
            LiveDirty::Rects(Vec::new())
        }
    }

    /// Rim row of curtain `k` at column `x` (tests: where the emerald edge must be).
    #[cfg(test)]
    pub(crate) fn rim_row(k: usize, x: usize, w: usize, h: usize, phase: f32) -> usize {
        (Self::rims(w, h, phase)[k][x] >> 8) as usize
    }

    /// Curtain height of `k` in px (tests).
    #[cfg(test)]
    pub(crate) fn curtain_height(k: usize, h: usize) -> usize {
        (CURTAINS[k].height * h as f32) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(w: u32, h: u32, phase: f32) -> Vec<u8> {
        let mut buf = vec![0u8; (w * h * 4) as usize];
        BorealisEngine::new().render_bgra_dirty(&mut buf, w, h, phase, false);
        buf
    }

    fn px(buf: &[u8], w: usize, x: usize, y: usize) -> [i32; 3] {
        let o = (y * w + x) * 4;
        [buf[o + 2] as i32, buf[o + 1] as i32, buf[o] as i32]
    }

    #[test]
    fn emission_spectrum_follows_altitude() {
        let g = emission(0.05);
        assert!(g[1] > g[0] && g[1] > g[2], "emerald at the rim {g:?}");
        let t = emission(0.48);
        assert!(t[1] > 150.0 && t[2] > 150.0 && t[0] < 30.0, "teal {t:?}");
        let v = emission(0.75);
        assert!(v[2] > v[1] && v[0] > v[1], "violet-crimson crown {v:?}");
        // Feathered below the rim (no paper-cutout edge, but it does fade out), tall and soft above.
        let lut = CurtainLut::build(&CURTAINS[1], 1080);
        let at = |d_px: f32| {
            let i = (((d_px * 256.0) as i32 - lut.lo_q8) >> 6) as usize;
            lut.veil[i.min(lut.veil.len() - 1)][1]
        };
        assert!(at(-1.0) > 0 && at(6.0) > at(-1.0) / 2, "soft feathered rim: {} vs {}", at(6.0), at(-1.0));
        assert!(at(40.0) < at(-1.0) / 8, "fades out below: {} vs {}", at(40.0), at(-1.0));
        assert!(at(lut.hi_q8 as f32 / 256.0 - 0.5) <= 1, "bloom ends at zero");
        // The feather is monotone: no dark band under the rim.
        let mut last = at(0.0);
        for d in 1..60 {
            let v = at(d as f32);
            assert!(v <= last, "monotone feather at {d}px");
            last = v;
        }
        assert!(at(-60.0) > at(-1.0) / 4, "tall soft decay upward");
        // The ray drapes are broad and gentle: modulation within 0.72..1.08 of the veil.
        let (veil, rays) = BorealisEngine::drapes(&CURTAINS[1], 1920, 1080, 1920, 3.0);
        for x in 200..1400 {
            if veil[x] > 200 {
                let r = rays[x] as f32 / veil[x] as f32;
                assert!((0.70..=1.10).contains(&r), "ray contrast {r} at {x}");
            }
        }
    }

    #[test]
    fn rim_is_emerald_crown_is_violet_sky_is_dark() {
        let (w, h) = (640usize, 360usize);
        let buf = frame(w as u32, h as u32, 7.0);
        // Main curtain, column in its brightest stretch.
        let (mut green_rim, mut violet_crown) = (0, 0);
        for x in (w / 8..w / 2).step_by(3) {
            let rim = BorealisEngine::rim_row(1, x, w, h, 7.0);
            let hp = BorealisEngine::curtain_height(1, h);
            // The emerald emission peaks just above the soft lower border.
            let p = px(&buf, w, x, rim.saturating_sub((hp as f32 * PEAK_HF) as usize));
            if p[1] > p[0] && p[1] > p[2] && p[1] > 60 {
                green_rim += 1;
            }
            let c = px(&buf, w, x, rim.saturating_sub(hp * 82 / 100));
            if c[2] > c[1] && c[0] > c[1] {
                violet_crown += 1;
            }
            // Well below the (feathered) rim the sky is dark again, where no lower curtain hangs.
            if (x as f32) < CURTAINS[2].x0 * w as f32 {
                let below = px(&buf, w, x, (rim + h * 8 / 100).min(h - 1));
                assert!(below.iter().all(|&v| v < 40), "dark below the rim at x={x}: {below:?}");
            }
        }
        assert!(green_rim > 25, "emerald rim columns: {green_rim}");
        assert!(violet_crown > 25, "violet crown columns: {violet_crown}");
        // The zenith stays deep midnight.
        let top = px(&buf, w, 3, 0);
        assert_eq!(top, [2, 6, 16]);
    }

    #[test]
    fn incremental_band_matches_full_and_animates() {
        let (w, h) = (400u32, 260u32);
        let mut eng = BorealisEngine::new();
        let mut a = vec![0u8; (w * h * 4) as usize];
        assert_eq!(eng.render_bgra_dirty(&mut a, w, h, 1.0, true), LiveDirty::Full);
        let mut last = a.clone();
        for step in 1..6 {
            let phase = 1.0 + step as f32 * 0.4;
            let LiveDirty::Band { y0, y1 } = eng.render_bgra_dirty(&mut a, w, h, phase, true) else { panic!("band") };
            assert!(y1 - y0 < h);
            assert!(a == frame(w, h, phase), "incremental == full at {phase}");
            assert!(a != last, "animation advances");
            last = a.clone();
        }
    }

    #[test]
    fn bayer4_is_balanced_and_smooths_shallow_ramp_without_clipping() {
        let sum: i32 = BAYER4.iter().flatten().sum();
        assert_eq!(sum, 0, "4x4 Bayer matrix must have zero DC bias");
        for row in &BAYER4 {
            for &v in row {
                assert!((-128..128).contains(&v), "Q8 offset {v} out of [-0.5, +0.5) LSB");
            }
        }
        // Exact bounds 0 and 255 must never clip/wrap or introduce noise.
        for y in 0..4 {
            for x in 0..4 {
                assert_eq!(dither_q8_u8(0, x, y), 0);
                assert_eq!(dither_q8_u8(255 << 8, x, y), 255);
                assert_eq!(dither_q8_u8(16 << 8, x, y), 16);
            }
        }
        // Shallow 1-step ramp from 16.0 to 17.0 in 1/16 LSB steps: spatial mean increases monotonically
        // and stays strictly within [16, 17].
        let mut prev_sum = 0u32;
        for step in 0..=16 {
            let val_q8 = (16 << 8) + step * 16;
            let mut tile_sum = 0u32;
            for y in 0..4 {
                for x in 0..4 {
                    let q = dither_q8_u8(val_q8, x, y);
                    assert!(q == 16 || q == 17, "unexpected value {q} at step {step}");
                    tile_sum += q;
                }
            }
            assert!(tile_sum >= prev_sum, "non-monotone ramp at step {step}");
            prev_sum = tile_sum;
        }
        assert_eq!(prev_sum, 17 * 16);
    }

    #[test]
    fn coarse_path_incremental_matches_full_and_avx2_matches_scalar() {
        use super::super::{build_overlay_row_index, composite_overlay_all, composite_overlay_rect, OverlayPx};
        // Exercise both exact-multiple and non-multiple wide dimensions (`>= HALF_RATE_MIN_W`),
        // including semi-transparent desktop icon overlays so zero pixels double-blend.
        for &(w, h) in &[(2560u32, 160u32), (2567u32, 165u32)] {
            let (iw, ih) = (w as usize, h as usize);
            let stride = iw * 4;
            let mut ov_px = Vec::new();
            for y in (10..ih.saturating_sub(10)).step_by(3) {
                for x in (16..200).step_by(5) {
                    ov_px.push(OverlayPx {
                        off: (y * stride + x * 4) as u32,
                        pb: 80,
                        pg: 90,
                        pr: 100,
                        inv_a: 128,
                    });
                }
            }
            let ov_idx = build_overlay_row_index(&ov_px, stride, ih);

            let mut eng = BorealisEngine::new();
            let mut buf = vec![0u8; stride * ih];
            assert_eq!(eng.render_bgra_dirty(&mut buf, w, h, 3.0, true), LiveDirty::Full);
            composite_overlay_all(&mut buf, &ov_px);

            let mut want = frame(w, h, 3.0);
            composite_overlay_all(&mut want, &ov_px);
            assert!(buf == want, "full + overlay match at {w}x{h}");

            let dt = 0.45f32 / 144.0;
            let mut prev = buf.clone();
            for step in 1..=6 {
                // Mix 0.25x-speed fine steps and larger jumps.
                let phase = 3.0 + if step <= 3 { step as f32 * dt * 0.25 } else { step as f32 * 0.35 };
                let LiveDirty::Rects(rects) = eng.render_bgra_dirty(&mut buf, w, h, phase, true) else {
                    panic!("expected LiveDirty::Rects at {w}x{h} step {step}");
                };
                for r in &rects {
                    assert!(!r.is_empty() && r.x0 >= 0 && r.y0 >= 0 && r.x1 <= w as i32 && r.y1 <= h as i32);
                    composite_overlay_rect(&mut buf, &ov_px, &ov_idx, stride, *r);
                }
                let mut truth = frame(w, h, phase);
                composite_overlay_all(&mut truth, &ov_px);
                assert!(buf == truth, "incremental + overlay != full + overlay at {w}x{h} phase {phase}");
                assert!(buf != prev, "must advance smoothly at {w}x{h} step {step}");
                prev.copy_from_slice(&buf);
            }
            // Verify AVX2 path matches portable scalar fallback bit-for-bit.
            let mut scalar_eng = BorealisEngine::new();
            scalar_eng.has_avx2 = false;
            let mut scalar_buf = vec![0u8; stride * ih];
            scalar_eng.render_bgra_dirty(&mut scalar_buf, w, h, 4.4, false);
            assert!(scalar_buf == frame(w, h, 4.4), "AVX2 != scalar at {w}x{h}");
        }
    }

    #[test]
    #[ignore]
    fn bench_borealis_4k_cpu() {
        use super::super::{coalesce_present_rects, MAX_PRESENT_STRIPS};
        fn process_cpu_ns() -> u64 {
            let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
            unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
            ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
        }
        let (w, h) = (3840u32, 2160u32);
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let mut eng = BorealisEngine::new();
        let dt = 0.45f32 / 144.0;
        eng.render_bgra_dirty(&mut buf, w, h, 10.0, false);
        for i in 1..=5 {
            eng.render_bgra_dirty(&mut buf, w, h, 10.0 + i as f32 * dt, true);
        }
        let frames = 60usize;
        let mut dirty_px_total = 0u64;
        let mut shm_px_total = 0u64;
        let mut rect_count_total = 0usize;
        let t_wall0 = std::time::Instant::now();
        let t_cpu0 = process_cpu_ns();
        for i in 0..frames {
            let phase = 10.0 + (6 + i) as f32 * dt;
            match eng.render_bgra_dirty(&mut buf, w, h, phase, true) {
                LiveDirty::Rects(ref rects) => {
                    rect_count_total += rects.len();
                    for rc in rects {
                        dirty_px_total += (rc.x1 - rc.x0).max(0) as u64 * (rc.y1 - rc.y0).max(0) as u64;
                    }
                    let strips = coalesce_present_rects(rects, w, h, MAX_PRESENT_STRIPS);
                    for rc in &strips {
                        shm_px_total += (rc.x1 - rc.x0).max(0) as u64 * (rc.y1 - rc.y0).max(0) as u64;
                    }
                }
                LiveDirty::Band { y0, y1 } => {
                    let px = u64::from(y1.saturating_sub(y0)) * u64::from(w);
                    dirty_px_total += px;
                    shm_px_total += px;
                }
                LiveDirty::Full => {
                    let px = u64::from(w) * u64::from(h);
                    dirty_px_total += px;
                    shm_px_total += px;
                }
            }
        }
        let wall_ms = t_wall0.elapsed().as_secs_f64() * 1000.0 / frames as f64;
        let cpu_ms = (process_cpu_ns() - t_cpu0) as f64 / 1e6 / frames as f64;
        let avg_dirty_px = dirty_px_total as f64 / frames as f64;
        let avg_shm_px = shm_px_total as f64 / frames as f64;
        let avg_rects = rect_count_total as f64 / frames as f64;
        let cpu_pct_144 = (cpu_ms * 144.0 / 1000.0) / 16.0 * 100.0;
        let cpu_pct_60 = (cpu_ms * 60.0 / 1000.0) / 16.0 * 100.0;
        eprintln!(
            "BENCH_4K_60F: cpu={cpu_ms:.3} ms/f | wall={wall_ms:.3} ms/f | dirty={avg_dirty_px:.0} px ({:.1}%, {avg_rects:.0} rects) | shm={avg_shm_px:.0} px ({:.1}%) | 16-core@144fps={cpu_pct_144:.2}% | 16-core@60fps={cpu_pct_60:.2}%",
            avg_dirty_px * 100.0 / f64::from(w * h),
            avg_shm_px * 100.0 / f64::from(w * h),
        );
        let last_phase = 10.0 + (6 + frames - 1) as f32 * dt;
        let mut full_buf = vec![0u8; (w * h * 4) as usize];
        BorealisEngine::new().render_bgra_dirty(&mut full_buf, w, h, last_phase, false);
        assert!(buf == full_buf, "4K incremental != full at phase {last_phase}");
    }
}
