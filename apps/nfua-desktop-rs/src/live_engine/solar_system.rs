//! Native-4K 3D NASA-textured + procedural Solar System live wallpaper (`solar-system`).
//!
//! Planetary texture maps derived from NASA / JPL / Hubble / Cassini / New Horizons data &
//! Solar System Scope (CC-BY 4.0).
//!
//! Features:
//! - Deep cosmic backdrop with subtle Milky Way dust lane, pinpoint spectral stars, and
//!   zero-DC-bias 4x4 ordered Bayer dithering (cached per size/theme/hue-step).
//! - Blazing animated Sun sampled from NASA SDO imagery with limb darkening and seamless
//!   volumetric Gaussian coronal bloom + streamers.
//! - All 8 planets + Pluto (9 worlds!) orbiting on inclined Keplerian ellipses with true 3D
//!   depth sorting around the Sun, plus Earth's Moon, 3 Galilean moons around Jupiter, Titan
//!   around Saturn, Charon around Pluto, and a 180-body Asteroid Belt.
//! - Real NASA/Hubble/Cassini/New Horizons equirectangular maps (bilinearly sampled on rotating
//!   tilted 3D spheres) with drifting Earth weather clouds, NASA Cassini Saturn ring radial strip
//!   with true back/front occlusion & shadows, 3D Sun-facing day/night shading, and atmospheric
//!   limb glow.
//! - 160 Hz pointer 3D camera tilt parallax, full [`LiveColor`] harmony, and bit-exact
//!   incremental 32x32 tile dirty updates with baked static orbits and per-tile signatures.

use super::palette::{self, Rgb};
use super::{live_pool, lock, split_rows, DirtyRect, LiveColor, LiveDirty};
use std::f32::consts::TAU;
use std::ffi::c_void;
use std::sync::OnceLock;

const TILE: usize = 32;
const POOL_MIN_PX: i64 = 160_000;
const CAM_DIST: f32 = 3.6;
const HUE_STEP_DEG: f32 = 6.0;
const BASE_PITCH_DEG: f32 = 24.5;
const MIN_PITCH_DEG: f32 = 5.0;
const MAX_PITCH_DEG: f32 = 82.0;
const TWINKLE_STAR_COUNT: u32 = 44;
const ASTEROID_COUNT: u32 = 180;
const ORBIT_SEGMENTS_INNER: usize = 108;
const ORBIT_SEGMENTS_OUTER: usize = 160;
const EXP_LUT_N: usize = 2048;
const EXP_LUT_MAX: f32 = 12.0;

/// 4x4 ordered Bayer matrix in 32nds of an LSB (`[-15, +15]`, zero DC bias).
#[cfg(test)]
const BAYER4_32: [[i32; 4]; 4] = [
    [-15, 1, -11, 5],
    [9, -7, 13, -3],
    [-9, 7, -13, 3],
    [15, -1, 11, -5],
];

const BAYER4_F32: [[f32; 4]; 4] = [
    [-15.0 / 32.0, 1.0 / 32.0, -11.0 / 32.0, 5.0 / 32.0],
    [9.0 / 32.0, -7.0 / 32.0, 13.0 / 32.0, -3.0 / 32.0],
    [-9.0 / 32.0, 7.0 / 32.0, -13.0 / 32.0, 3.0 / 32.0],
    [15.0 / 32.0, -1.0 / 32.0, 11.0 / 32.0, -5.0 / 32.0],
];

#[inline(always)]
fn bayer_f32(x: usize, y: usize) -> f32 {
    BAYER4_F32[y & 3][x & 3]
}

#[inline(always)]
fn quantize_dither(v: f32, d: f32) -> u8 {
    (v + d + 0.5).clamp(0.0, 255.0) as u8
}

#[cfg(test)]
#[inline(always)]
fn store_px(p: &mut [u8], c: Rgb, x: i32, y: i32) {
    let d = -bayer_f32(x as usize, y as usize);
    p[2] = quantize_dither(c[0], d);
    p[1] = quantize_dither(c[1], d);
    p[0] = quantize_dither(c[2], d);
    p[3] = 255;
}

#[inline(always)]
fn store_px_row(row: &mut [u8], x: usize, c: Rgb, bayer_row: &[f32; 4]) {
    let d = -bayer_row[x & 3];
    let o = x * 4;
    row[o + 2] = quantize_dither(c[0], d);
    row[o + 1] = quantize_dither(c[1], d);
    row[o] = quantize_dither(c[2], d);
    row[o + 3] = 255;
}

#[inline(always)]
fn load_px_row(row: &[u8], x: usize) -> Rgb {
    let o = x * 4;
    [f32::from(row[o + 2]), f32::from(row[o + 1]), f32::from(row[o])]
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
fn screen(d: Rgb, c: Rgb) -> Rgb {
    [
        d[0] + (255.0 - d[0]) * (c[0] * (1.0 / 255.0)).min(1.0),
        d[1] + (255.0 - d[1]) * (c[1] * (1.0 / 255.0)).min(1.0),
        d[2] + (255.0 - d[2]) * (c[2] * (1.0 / 255.0)).min(1.0),
    ]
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

fn exp_neg_lut() -> &'static [f32; EXP_LUT_N + 1] {
    static LUT: OnceLock<Box<[f32; EXP_LUT_N + 1]>> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut arr = Box::new([0.0f32; EXP_LUT_N + 1]);
        for i in 0..=EXP_LUT_N {
            arr[i] = (-(i as f32) * EXP_LUT_MAX / EXP_LUT_N as f32).exp();
        }
        arr
    })
}

#[inline(always)]
fn exp_neg_with(lut: &[f32; EXP_LUT_N + 1], x: f32) -> f32 {
    if x >= EXP_LUT_MAX {
        return 0.0;
    }
    let f = x.max(0.0) * (EXP_LUT_N as f32 / EXP_LUT_MAX);
    let i = (f as usize).min(EXP_LUT_N - 1);
    let t = f - i as f32;
    lut[i] + (lut[i + 1] - lut[i]) * t
}

#[inline(always)]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline(always)]
fn mix_tile_sig(sig: &mut (u64, u64), h: u64) {
    sig.0 = sig.0.rotate_left(13).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ h;
    sig.1 = sig.1.wrapping_add(splitmix64(h ^ sig.0));
}

/// Quantize `phase` in `[0, 1000)` onto `n_bins` evenly spaced bins across the full cycle so
/// `phase = 0.0` and `phase = 1000.0` always land on the exact same bin (0) with zero seam.
#[inline(always)]
fn quant_phase_bin(phase: f32, n_bins: u32) -> (u32, f32) {
    let n = n_bins.max(1);
    let b = ((phase * (n as f32 * 0.001)).round() as u32) % n;
    (b, b as f32 * (1000.0 / n as f32))
}

#[inline(always)]
fn pack_sig(tag: u64, id: u64, a: u32, b: u32) -> u64 {
    splitmix64((tag << 56) ^ (id << 32) ^ u64::from(a))
        ^ splitmix64((u64::from(b) << 16) ^ (tag << 4) ^ id.rotate_left(17))
}

#[inline(always)]
fn floor_i32(x: f32) -> i32 {
    let i = x as i32;
    if (i as f32) > x { i - 1 } else { i }
}

#[inline(always)]
fn ceil_i32(x: f32) -> i32 {
    let i = x as i32;
    if (i as f32) < x { i + 1 } else { i }
}

/// Fast normalized longitude `u = atan2(y, x) / TAU + 0.5` in `[0, 1]` (max error < 8e-6 turns).
#[inline(always)]
fn fast_lon_u(y: f32, x: f32) -> f32 {
    let ax = x.abs();
    let ay = y.abs();
    let swap = ay > ax;
    let denom = if swap { ay } else { ax };
    if denom < 1e-12 {
        return 0.5;
    }
    let z = (if swap { ax } else { ay }) / denom;
    let z2 = z * z;
    let mut r = z
        * (0.159_133_6
            + z2 * (-0.052_568_8 + z2 * (0.028_670_3 + z2 * (-0.013_549_3 + 0.003_316_0 * z2))));
    if swap {
        r = 0.25 - r;
    }
    if x < 0.0 {
        r = 0.5 - r;
    }
    if y < 0.0 { 0.5 - r } else { 0.5 + r }
}

/// Fast normalized latitude `v = 0.5 - asin(z) / PI` in `[0, 1]` (max error < 2.2e-5).
#[inline(always)]
fn fast_lat_v(z: f32) -> f32 {
    let a = z.abs().min(1.0);
    let poly = 0.499_978_5 + a * (-0.067_518_1 + a * (0.023_638_0 - 0.005_961_7 * a));
    let r = 0.5 - (1.0 - a).sqrt() * poly;
    if z < 0.0 { 0.5 + r } else { 0.5 - r }
}

/// Fast range-reduced sine approximation with zero libm calls (max error < 0.00016).
#[inline(always)]
// The polynomial coefficients are a minimax fit; the first one only resembles pi / 2.
#[allow(clippy::approx_constant)]
fn fast_sin(x: f32) -> f32 {
    let mut t = x * (1.0 / TAU);
    let k = if t >= 0.0 { (t + 0.5) as i32 } else { (t - 0.5) as i32 };
    t -= k as f32;
    let y = t * 4.0;
    let u = if y > 1.0 {
        2.0 - y
    } else if y < -1.0 {
        -2.0 - y
    } else {
        y
    };
    let u2 = u * u;
    u * (1.570_796_3 + u2 * (-0.645_964_1 + u2 * (0.079_692_6 - 0.004_681_8 * u2)))
}

#[inline(always)]
fn fast_cos(x: f32) -> f32 {
    fast_sin(x + std::f32::consts::FRAC_PI_2)
}

type Vec3 = [f32; 3];

#[inline(always)]
fn dot3(a: Vec3, b: Vec3) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline(always)]
fn cross3(a: Vec3, b: Vec3) -> Vec3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline(always)]
fn add3(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

#[inline(always)]
fn mul3(a: Vec3, s: f32) -> Vec3 {
    [a[0] * s, a[1] * s, a[2] * s]
}

#[inline(always)]
fn norm3(a: Vec3) -> Vec3 {
    let l2 = dot3(a, a);
    if l2 > 1e-12 {
        mul3(a, 1.0 / l2.sqrt())
    } else {
        [0.0, 0.0, 1.0]
    }
}

/// Smooth 2D lattice hash in `[0, 1]` for Milky Way cloud & dust-lane fBm.
#[inline(always)]
fn mw_hash2(ix: i32, iy: i32) -> f32 {
    let mut h = (ix as u32).wrapping_mul(374_761_393)
        ^ (iy as u32).wrapping_mul(668_265_263);
    h = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
    ((h ^ (h >> 16)) & 0x00ff_ffff) as f32 * (1.0 / 16_777_215.0)
}

#[inline(always)]
fn mw_noise2(x: f32, y: f32) -> f32 {
    let ix = floor_i32(x);
    let iy = floor_i32(y);
    let fx = x - ix as f32;
    let fy = y - iy as f32;
    let ux = fx * fx * fx * (fx * (fx * 6.0 - 15.0) + 10.0);
    let uy = fy * fy * fy * (fy * (fy * 6.0 - 15.0) + 10.0);
    let a = mw_hash2(ix, iy);
    let b = mw_hash2(ix + 1, iy);
    let c = mw_hash2(ix, iy + 1);
    let d = mw_hash2(ix + 1, iy + 1);
    (a + (b - a) * ux) + ((c + (d - c) * ux) - (a + (b - a) * ux)) * uy
}

/// 5-octave rotated-domain 2D fBm in `[0, 1]` with zero axial grid artifacts at 4K.
#[inline(always)]
fn mw_fbm5(mut x: f32, mut y: f32) -> f32 {
    let mut sum = 0.0f32;
    let mut amp = 0.50f32;
    for _ in 0..5 {
        sum += amp * mw_noise2(x, y);
        let nx = 1.62 * x - 1.22 * y + 17.3;
        let ny = 1.22 * x + 1.62 * y - 11.7;
        x = nx;
        y = ny;
        amp *= 0.50;
    }
    sum * (1.0 / 0.96875)
}

/// 4-octave billowy ridged noise in `[0, 1]` for organic dark molecular dust lanes (Great Rift).
#[inline(always)]
fn mw_ridged4(mut x: f32, mut y: f32) -> f32 {
    let mut sum = 0.0f32;
    let mut amp = 0.52f32;
    for _ in 0..4 {
        let r = 1.0 - (mw_noise2(x, y) * 2.0 - 1.0).abs();
        sum += amp * r * r;
        let nx = 1.68 * x + 1.18 * y - 9.1;
        let ny = -1.18 * x + 1.68 * y + 23.4;
        x = nx;
        y = ny;
        amp *= 0.50;
    }
    sum.clamp(0.0, 1.0)
}

/// Galactic plane projection (`u` = signed distance across the band, `v` = along the band from
/// bottom-left Sagittarius Core toward top-right Cygnus) + Great Rift dust optical extinction.
#[inline(always)]
fn milky_way_coords_and_dust(xn: f32, yf: f32, ar: f32, exp_lut: &[f32; EXP_LUT_N + 1]) -> (f32, f32, f32) {
    // Aspect-corrected coordinates centered slightly below-left of screen center.
    let px = (xn - 0.50) * ar;
    let py = yf - 0.50;
    // Tilted ~-31 deg: sweeps diagonally from bottom-left (Sagittarius core) to top-right (Cygnus).
    const COS_A: f32 = 0.857;
    const SIN_A: f32 = 0.515;
    let raw_v = px * COS_A - py * SIN_A;
    let raw_u = px * SIN_A + py * COS_A;

    // Gentle organic celestial warp so the band bends naturally like a real wide-field astrophoto.
    let warp_u = (mw_noise2(raw_v * 1.8 + 4.2, raw_u * 2.1 - 1.7) - 0.5) * 0.11;
    let u = raw_u + warp_u + 0.045 * (raw_v * 1.45).sin();
    let v = raw_v;

    // Great Rift dark molecular dust lane: two braided filament channels carving down the equator.
    let rift_w = mw_fbm5(v * 3.8 + 2.1, u * 6.5 - 3.4);
    let rift_u1 = u - (rift_w - 0.5) * 0.145 + 0.014;
    let rift_u2 = u + (rift_w - 0.5) * 0.115 - 0.055;
    let dust_tex = mw_ridged4(v * 6.2 + rift_w * 1.6, u * 11.5 - rift_w * 1.3);
    let dust_fine = mw_fbm5(v * 14.5 - 5.2, u * 22.0 + 3.8);
    let rift_env1 = exp_neg_with(exp_lut, rift_u1 * rift_u1 * 145.0);
    let rift_env2 = exp_neg_with(exp_lut, rift_u2 * rift_u2 * 190.0) * 0.65;
    let dust_density = ((rift_env1 + rift_env2) * (0.42 + 0.92 * dust_tex) * (0.65 + 0.55 * dust_fine))
        .clamp(0.0, 0.96);
    // Extinction factor in [0.08, 1.0]: 1.0 = clear sky, 0.08 = deep pitch-black Great Rift dust lane.
    let clear = 1.0 - dust_density * 0.92;
    (u, v, clear)
}

/// Smooth seam-free 3D spherical trig fBm in `[0, 1]`.
#[inline(always)]
fn sph_fbm(x: f32, y: f32, z: f32) -> f32 {
    let a = (x * 3.1 + (y * 2.7 + z * 1.9).sin()).sin();
    let b = (y * 5.3 - (z * 4.1 - x * 3.3).cos()).cos();
    let c = ((x * 8.7 + z * 7.3) * 0.7 + (y * 9.1).sin()).sin();
    (0.50 + 0.28 * a + 0.14 * b + 0.08 * c).clamp(0.0, 1.0)
}

#[inline]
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
    #[allow(dead_code)]
    fn set(&mut self, x: f32, y: f32, active: bool) {
        if !active {
            self.x = 0.5;
            self.y = 0.5;
            self.active = false;
            return;
        }
        let cx = if x.is_finite() { x.clamp(0.0, 1.0) } else { 0.5 };
        let cy = if y.is_finite() { y.clamp(0.0, 1.0) } else { 0.5 };
        const PTR_BINS: f32 = 96.0;
        let qx = (cx * PTR_BINS).round() / PTR_BINS;
        let qy = (cy * PTR_BINS).round() / PTR_BINS;
        // Hysteresis keeps sub-step (1-3px) cursor jitter from re-dirtying all orbit tiles.
        if !self.active || (cx - self.x).abs() >= (0.65 / PTR_BINS) || (cy - self.y).abs() >= (0.65 / PTR_BINS) {
            self.x = qx;
            self.y = qy;
            self.active = true;
        }
    }

    fn sig(self) -> (u32, u32, bool) {
        if self.active {
            (self.x.to_bits(), self.y.to_bits(), true)
        } else {
            (0, 0, false)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct BackdropKey {
    w: u32,
    h: u32,
    color: LiveColor,
    accent: [u8; 3],
    hue_step: i32,
}

#[derive(Clone, Copy)]
struct SpaceTheme {
    sky_edge: Rgb,
    sky_mid: Rgb,
    mw_dust: Rgb,
    mw_core: Rgb,
    orbit_tint: Rgb,
    star_tints: [Rgb; 4],
    ambient_tint: Rgb,
    ambient_mix: f32,
}

impl SpaceTheme {
    fn for_backdrop(color: LiveColor, accent: [u8; 3], hue_step_idx: i32) -> Self {
        let bh = step_hue(color, hue_step_idx);
        Self::build(color, accent, &bh)
    }

    fn build(color: LiveColor, accent: [u8; 3], hue: &Option<[[f32; 3]; 3]>) -> Self {
        let tones = theme_tones(color, accent);
        let base_stars = [hex(0xe4eeff), hex(0xc5dbff), hex(0xfff1d6), hex(0xffd8b2)];
        match tones {
            Some(t) => {
                let sky_edge = mix(hex(0x020309), with_luma(t.second, 6.0), 0.35);
                let sky_mid = mix(hex(0x070c1e), with_luma(mix(t.second, t.glow, 0.35), 14.0), 0.45);
                let mw_dust = palette::scale(mix(t.second, t.glow, 0.35), 0.28);
                let mw_core = palette::scale(mix(t.glow, t.core, 0.30), 0.20);
                let orbit_tint = mix(t.core, [220.0, 232.0, 255.0], 0.32);
                let star_tints = base_stars.map(|s| mix(s, t.core, 0.30));
                Self {
                    sky_edge,
                    sky_mid,
                    mw_dust,
                    mw_core,
                    orbit_tint,
                    star_tints,
                    ambient_tint: mix(t.second, t.glow, 0.45),
                    ambient_mix: 0.24,
                }
            }
            None => Self {
                sky_edge: hue_rot(hex(0x020309), hue),
                sky_mid: hue_rot(hex(0x070c1e), hue),
                mw_dust: hue_rot(hex(0x142554), hue),
                mw_core: hue_rot(hex(0x281d42), hue),
                orbit_tint: hue_rot(hex(0x9fc2ff), hue),
                star_tints: base_stars.map(|s| hue_rot(s, hue)),
                ambient_tint: hue_rot(hex(0x1c3168), hue),
                ambient_mix: if hue.is_some() { 0.22 } else { 0.0 },
            },
        }
    }
}

// ---------------------------------------------------------------------------
// 3D Camera & Keplerian Solar System Catalogue (All 8 Planets + Pluto!)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Camera {
    origin_x: f32,
    origin_y: f32,
    scale: f32,
    cam_x: Vec3,
    cam_y: Vec3,
    cam_z: Vec3,
}

impl Camera {
    fn from_pointer(w: u32, h: u32, ptr: PointerState, user_yaw_rad: f32, user_pitch_rad: f32) -> Self {
        let _ = ptr;
        let (wf, hf) = (w as f32, h as f32);
        let scale = hf.min(wf * (9.0 / 16.0));
        // Steady camera with optional user interactive 3D orbit rotation.
        let yaw = user_yaw_rad;
        let pitch = (BASE_PITCH_DEG.to_radians() + user_pitch_rad)
            .clamp(MIN_PITCH_DEG.to_radians(), MAX_PITCH_DEG.to_radians());
        let roll = (-6.2_f32).to_radians();

        let (sy, cy) = yaw.sin_cos();
        let (sp, cp) = pitch.sin_cos();
        let (sr, cr) = roll.sin_cos();

        let cam_z = [sy * cp, -cy * cp, sp];
        let right0 = norm3(cross3([0.0, 0.0, 1.0], cam_z));
        let down0 = norm3(cross3(right0, cam_z));

        let cam_x = [
            right0[0] * cr + down0[0] * sr,
            right0[1] * cr + down0[1] * sr,
            right0[2] * cr + down0[2] * sr,
        ];
        let cam_y = [
            -right0[0] * sr + down0[0] * cr,
            -right0[1] * sr + down0[1] * cr,
            -right0[2] * sr + down0[2] * cr,
        ];

        Self {
            origin_x: wf * 0.504,
            origin_y: hf * 0.505,
            scale,
            cam_x,
            cam_y,
            cam_z,
        }
    }

    #[inline(always)]
    fn project(&self, p: Vec3) -> (f32, f32, f32, f32) {
        let vx = dot3(p, self.cam_x);
        let vy = dot3(p, self.cam_y);
        let vz = dot3(p, self.cam_z);
        let persp = CAM_DIST / (CAM_DIST - vz).max(0.45);
        (
            self.origin_x + vx * persp * self.scale,
            self.origin_y + vy * persp * self.scale,
            vz,
            persp,
        )
    }

    #[inline(always)]
    fn world_to_cam(&self, v: Vec3) -> Vec3 {
        [dot3(v, self.cam_x), dot3(v, self.cam_y), dot3(v, self.cam_z)]
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PlanetKind {
    Mercury,
    Venus,
    Earth,
    Mars,
    Jupiter,
    Saturn,
    Uranus,
    Neptune,
    Pluto,
    Moon(MoonStyle),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MoonStyle {
    Luna,
    Io,
    Europa,
    Ganymede,
    Titan,
    Charon,
}

#[derive(Clone, Copy)]
struct RingSpec {
    inner: f32,
    outer: f32,
    is_saturn: bool,
}

#[derive(Clone, Copy)]
struct PlanetSpec {
    kind: PlanetKind,
    a: f32,
    ecc: f32,
    inc_deg: f32,
    asc_deg: f32,
    argp_deg: f32,
    m0_deg: f32,
    orb_turns_1000: i32,
    radius: f32,
    obliquity_deg: f32,
    tilt_az_deg: f32,
    spin0_deg: f32,
    spin_turns_1000: i32,
    orbit_tint: [u8; 3],
    atmo_col: [u8; 3],
    atmo_strength: f32,
    ring: Option<RingSpec>,
}

const PLANETS: [PlanetSpec; 9] = [
    PlanetSpec {
        kind: PlanetKind::Mercury,
        a: 0.122,
        ecc: 0.08,
        inc_deg: 7.0,
        asc_deg: 48.0,
        argp_deg: 29.0,
        m0_deg: 76.0,
        orb_turns_1000: 16,
        radius: 0.0082,
        obliquity_deg: 2.0,
        tilt_az_deg: 0.0,
        spin0_deg: 15.0,
        spin_turns_1000: 60,
        orbit_tint: [165, 162, 158],
        atmo_col: [0, 0, 0],
        atmo_strength: 0.0,
        ring: None,
    },
    PlanetSpec {
        kind: PlanetKind::Venus,
        a: 0.168,
        ecc: 0.01,
        inc_deg: 3.4,
        asc_deg: 76.0,
        argp_deg: 55.0,
        m0_deg: 255.0,
        orb_turns_1000: 10,
        radius: 0.0138,
        obliquity_deg: 177.0,
        tilt_az_deg: 30.0,
        spin0_deg: 40.0,
        spin_turns_1000: -45,
        orbit_tint: [232, 212, 168],
        atmo_col: [242, 224, 178],
        atmo_strength: 0.45,
        ring: None,
    },
    PlanetSpec {
        kind: PlanetKind::Earth,
        a: 0.226,
        ecc: 0.017,
        inc_deg: 0.5,
        asc_deg: 0.0,
        argp_deg: 102.0,
        m0_deg: 202.0,
        orb_turns_1000: 6,
        radius: 0.0154,
        obliquity_deg: 23.4,
        tilt_az_deg: 35.0,
        spin0_deg: 80.0,
        spin_turns_1000: 100,
        orbit_tint: [110, 188, 248],
        atmo_col: [100, 180, 245],
        atmo_strength: 0.78,
        ring: None,
    },
    PlanetSpec {
        kind: PlanetKind::Mars,
        a: 0.282,
        ecc: 0.055,
        inc_deg: 1.85,
        asc_deg: 49.0,
        argp_deg: 286.0,
        m0_deg: 90.0,
        orb_turns_1000: 4,
        radius: 0.0110,
        obliquity_deg: 25.2,
        tilt_az_deg: 65.0,
        spin0_deg: 130.0,
        spin_turns_1000: 95,
        orbit_tint: [222, 128, 88],
        atmo_col: [235, 148, 108],
        atmo_strength: 0.24,
        ring: None,
    },
    PlanetSpec {
        kind: PlanetKind::Jupiter,
        a: 0.435,
        ecc: 0.035,
        inc_deg: 1.3,
        asc_deg: 100.0,
        argp_deg: 273.0,
        m0_deg: 113.0,
        orb_turns_1000: 2,
        radius: 0.0375,
        obliquity_deg: 3.1,
        tilt_az_deg: 20.0,
        spin0_deg: 66.6,
        spin_turns_1000: 170,
        orbit_tint: [228, 198, 158],
        atmo_col: [240, 220, 190],
        atmo_strength: 0.22,
        ring: None,
    },
    PlanetSpec {
        kind: PlanetKind::Saturn,
        a: 0.552,
        ecc: 0.04,
        inc_deg: 2.5,
        asc_deg: 113.0,
        argp_deg: 339.0,
        m0_deg: 266.0,
        orb_turns_1000: 2,
        radius: 0.0290,
        obliquity_deg: 26.7,
        tilt_az_deg: 250.0,
        spin0_deg: 50.0,
        spin_turns_1000: 145,
        orbit_tint: [232, 212, 164],
        atmo_col: [240, 224, 184],
        atmo_strength: 0.24,
        ring: Some(RingSpec { inner: 1.28, outer: 2.26, is_saturn: true }),
    },
    PlanetSpec {
        kind: PlanetKind::Uranus,
        a: 0.642,
        ecc: 0.035,
        inc_deg: 0.8,
        asc_deg: 74.0,
        argp_deg: 96.0,
        m0_deg: 141.0,
        orb_turns_1000: 1,
        radius: 0.0196,
        obliquity_deg: 97.8,
        tilt_az_deg: 35.0,
        spin0_deg: 0.0,
        spin_turns_1000: -110,
        orbit_tint: [138, 220, 232],
        atmo_col: [148, 228, 238],
        atmo_strength: 0.42,
        ring: Some(RingSpec { inner: 1.48, outer: 1.72, is_saturn: false }),
    },
    PlanetSpec {
        kind: PlanetKind::Neptune,
        a: 0.706,
        ecc: 0.01,
        inc_deg: 1.8,
        asc_deg: 131.0,
        argp_deg: 273.0,
        m0_deg: 56.0,
        orb_turns_1000: 1,
        radius: 0.0190,
        obliquity_deg: 28.3,
        tilt_az_deg: 235.0,
        spin0_deg: 210.0,
        spin_turns_1000: 120,
        orbit_tint: [108, 160, 245],
        atmo_col: [90, 148, 248],
        atmo_strength: 0.50,
        ring: None,
    },
    PlanetSpec {
        kind: PlanetKind::Pluto,
        a: 0.766,
        ecc: 0.022,
        inc_deg: 2.8,
        asc_deg: 128.0,
        argp_deg: 6.0,
        m0_deg: 37.0,
        orb_turns_1000: 1,
        radius: 0.0080,
        obliquity_deg: 122.5,
        tilt_az_deg: 210.0,
        spin0_deg: 22.0,
        spin_turns_1000: -68,
        orbit_tint: [212, 192, 174],
        atmo_col: [195, 206, 224],
        atmo_strength: 0.14,
        ring: None,
    },
];

const SUN_WORLD_RADIUS: f32 = 0.050;

/// Evaluate a Keplerian orbital point in 3D world space for eccentric anomaly `ea`.
fn kepler_point(spec: &PlanetSpec, ea: f32) -> Vec3 {
    let b = spec.a * (1.0 - spec.ecc * spec.ecc).sqrt();
    let (se, ce) = ea.sin_cos();
    let x_orb = spec.a * (ce - spec.ecc);
    let y_orb = b * se;

    let (sw, cw) = spec.argp_deg.to_radians().sin_cos();
    let x1 = x_orb * cw - y_orb * sw;
    let y1 = x_orb * sw + y_orb * cw;

    let (si, ci) = spec.inc_deg.to_radians().sin_cos();
    let x2 = x1;
    let y2 = y1 * ci;
    let z2 = y1 * si;

    let (so, co) = spec.asc_deg.to_radians().sin_cos();
    [x2 * co - y2 * so, x2 * so + y2 * co, z2]
}

fn solve_eccentric_anomaly(mean_anom: f32, ecc: f32) -> f32 {
    let mut ea = mean_anom + ecc * mean_anom.sin();
    for _ in 0..2 {
        let (s, c) = ea.sin_cos();
        let f = ea - ecc * s - mean_anom;
        let fp = 1.0 - ecc * c;
        ea -= f / fp;
    }
    ea
}

fn planet_world_pos(spec: &PlanetSpec, phase: f32) -> Vec3 {
    let m = spec.m0_deg.to_radians() + phase * (spec.orb_turns_1000 as f32 * TAU / 1000.0);
    let ea = solve_eccentric_anomaly(m, spec.ecc);
    kepler_point(spec, ea)
}

/// Build orthonormal rotating body frame `(rot_u, rot_v, pole)` in world space.
fn planet_spin_frame(obliquity_deg: f32, tilt_az_deg: f32, spin_rad: f32) -> (Vec3, Vec3, Vec3) {
    let (st, ct) = obliquity_deg.to_radians().sin_cos();
    let (sa, ca) = tilt_az_deg.to_radians().sin_cos();
    let pole = norm3([st * ca, st * sa, ct]);
    let ref_v = if pole[2].abs() < 0.92 { [0.0, 0.0, 1.0] } else { [1.0, 0.0, 0.0] };
    let eq_u0 = norm3(cross3(ref_v, pole));
    let eq_v0 = cross3(pole, eq_u0);
    let (ss, cs) = spin_rad.sin_cos();
    let rot_u = add3(mul3(eq_u0, cs), mul3(eq_v0, ss));
    let rot_v = add3(mul3(eq_u0, -ss), mul3(eq_v0, cs));
    (rot_u, rot_v, pole)
}

// ---------------------------------------------------------------------------
// Embedded NASA / Hubble / Cassini / New Horizons Textures & UV Sampling
// ---------------------------------------------------------------------------

const TEX_SUN: &[u8] = include_bytes!("../../assets/solar/sun.jpg");
const TEX_MERCURY: &[u8] = include_bytes!("../../assets/solar/mercury.jpg");
const TEX_VENUS: &[u8] = include_bytes!("../../assets/solar/venus.jpg");
const TEX_EARTH: &[u8] = include_bytes!("../../assets/solar/earth.jpg");
const TEX_EARTH_CLOUDS: &[u8] = include_bytes!("../../assets/solar/earth_clouds.jpg");
const TEX_MOON: &[u8] = include_bytes!("../../assets/solar/moon.jpg");
const TEX_MARS: &[u8] = include_bytes!("../../assets/solar/mars.jpg");
const TEX_JUPITER: &[u8] = include_bytes!("../../assets/solar/jupiter.jpg");
const TEX_SATURN: &[u8] = include_bytes!("../../assets/solar/saturn.jpg");
const TEX_SATURN_RING: &[u8] = include_bytes!("../../assets/solar/saturn_ring.png");
const TEX_URANUS: &[u8] = include_bytes!("../../assets/solar/uranus.jpg");
const TEX_NEPTUNE: &[u8] = include_bytes!("../../assets/solar/neptune.jpg");
const TEX_PLUTO: &[u8] = include_bytes!("../../assets/solar/pluto.jpg");

struct EquirectTex {
    w: usize,
    h: usize,
    /// Row stride (`w + 1`) with column `w` duplicating column `0` for branchless wrap sampling.
    stride: usize,
    wf: f32,
    hf: f32,
    hf_max: f32,
    /// Packed `[r, g, b, tag]`, where `tag` is `255` on Earth's oceans or cloud luminance.
    px: Vec<[u8; 4]>,
}

impl EquirectTex {
    #[inline(always)]
    fn uv_offsets(&self, u: f32, v: f32) -> (usize, usize, f32, f32) {
        let mut fx = u * self.wf - 0.5;
        if fx < 0.0 {
            fx += self.wf;
        }
        let x0 = (fx as usize).min(self.w - 1);
        let tx = fx - x0 as f32;

        let fy = (v * self.hf - 0.5).clamp(0.0, self.hf_max);
        let y0 = fy as usize;
        let ty = fy - y0 as f32;
        let y1 = (y0 + 1).min(self.h - 1);
        (y0 * self.stride + x0, y1 * self.stride + x0, tx, ty)
    }

    #[inline(always)]
    fn sample_dir(&self, bx: f32, by: f32, bz: f32) -> (Rgb, f32) {
        let (r0, r1, tx, ty) = self.uv_offsets(fast_lon_u(by, bx), fast_lat_v(bz));
        let px = &self.px;
        let p00 = px[r0];
        let p10 = px[r0 + 1];
        let p01 = px[r1];
        let p11 = px[r1 + 1];

        let itx = 1.0 - tx;
        let ity = 1.0 - ty;
        let w00 = itx * ity;
        let w10 = tx * ity;
        let w01 = itx * ty;
        let w11 = tx * ty;

        let r = f32::from(p00[0]) * w00 + f32::from(p10[0]) * w10 + f32::from(p01[0]) * w01 + f32::from(p11[0]) * w11;
        let g = f32::from(p00[1]) * w00 + f32::from(p10[1]) * w10 + f32::from(p01[1]) * w01 + f32::from(p11[1]) * w11;
        let b = f32::from(p00[2]) * w00 + f32::from(p10[2]) * w10 + f32::from(p01[2]) * w01 + f32::from(p11[2]) * w11;
        let a = f32::from(p00[3]) * w00 + f32::from(p10[3]) * w10 + f32::from(p01[3]) * w01 + f32::from(p11[3]) * w11;
        ([r, g, b], a * (1.0 / 255.0))
    }

    #[inline(always)]
    fn sample_dir_rgb(&self, bx: f32, by: f32, bz: f32) -> Rgb {
        let (r0, r1, tx, ty) = self.uv_offsets(fast_lon_u(by, bx), fast_lat_v(bz));
        let px = &self.px;
        let p00 = px[r0];
        let p10 = px[r0 + 1];
        let p01 = px[r1];
        let p11 = px[r1 + 1];

        let itx = 1.0 - tx;
        let ity = 1.0 - ty;
        let w00 = itx * ity;
        let w10 = tx * ity;
        let w01 = itx * ty;
        let w11 = tx * ty;

        [
            f32::from(p00[0]) * w00 + f32::from(p10[0]) * w10 + f32::from(p01[0]) * w01 + f32::from(p11[0]) * w11,
            f32::from(p00[1]) * w00 + f32::from(p10[1]) * w10 + f32::from(p01[1]) * w01 + f32::from(p11[1]) * w11,
            f32::from(p00[2]) * w00 + f32::from(p10[2]) * w10 + f32::from(p01[2]) * w01 + f32::from(p11[2]) * w11,
        ]
    }

    #[inline(always)]
    fn sample_dir_tag(&self, bx: f32, by: f32, bz: f32) -> f32 {
        let (r0, r1, tx, ty) = self.uv_offsets(fast_lon_u(by, bx), fast_lat_v(bz));
        let px = &self.px;
        let itx = 1.0 - tx;
        let ity = 1.0 - ty;
        let a = f32::from(px[r0][3]) * (itx * ity)
            + f32::from(px[r0 + 1][3]) * (tx * ity)
            + f32::from(px[r1][3]) * (itx * ty)
            + f32::from(px[r1 + 1][3]) * (tx * ty);
        a * (1.0 / 255.0)
    }
}

struct GdkPixbufLoaderApi {
    new_with_type: unsafe extern "C" fn(*const libc::c_char, *mut *mut c_void) -> *mut c_void,
    write: unsafe extern "C" fn(*mut c_void, *const u8, usize, *mut *mut c_void) -> libc::c_int,
    close: unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> libc::c_int,
    get_pixbuf: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    get_width: unsafe extern "C" fn(*const c_void) -> libc::c_int,
    get_height: unsafe extern "C" fn(*const c_void) -> libc::c_int,
    get_rowstride: unsafe extern "C" fn(*const c_void) -> libc::c_int,
    get_n_channels: unsafe extern "C" fn(*const c_void) -> libc::c_int,
    get_bits_per_sample: unsafe extern "C" fn(*const c_void) -> libc::c_int,
    get_pixels: unsafe extern "C" fn(*const c_void) -> *const u8,
    unref: unsafe extern "C" fn(*mut c_void),
    err_free: Option<unsafe extern "C" fn(*mut c_void)>,
}

impl GdkPixbufLoaderApi {
    /// GLib/GObject/gdk-pixbuf register static `.rodata` string pointers into process-global
    /// `g_intern_static_string` tables and MUST NEVER be `dlclose`d (doing so unmaps `.rodata`
    /// and triggers a SIGSEGV in `__strcmp_avx2` on the next `gdk_pixbuf_*` call). Always load
    /// with `RTLD_NODELETE` and keep resident for process lifetime.
    unsafe fn load() -> Option<Self> {
        unsafe {
            let flags = libc::RTLD_LAZY | libc::RTLD_NODELETE;
            let lib = libc::dlopen(c"libgdk_pixbuf-2.0.so.0".as_ptr(), flags);
            if lib.is_null() {
                return None;
            }
            let gobj = libc::dlopen(c"libgobject-2.0.so.0".as_ptr(), flags);
            let glib = libc::dlopen(c"libglib-2.0.so.0".as_ptr(), flags);

            macro_rules! sym {
                ($h:expr, $name:expr, $ty:ty) => {{
                    let p = libc::dlsym($h, $name.as_ptr());
                    if p.is_null() {
                        return None;
                    }
                    std::mem::transmute::<*mut c_void, $ty>(p)
                }};
            }

            let unref_h = if !gobj.is_null() { gobj } else { lib };
            let err_free = if !glib.is_null() {
                let p = libc::dlsym(glib, c"g_error_free".as_ptr());
                (!p.is_null()).then(|| std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void)>(p))
            } else {
                None
            };

            let api = Self {
                new_with_type: sym!(lib, c"gdk_pixbuf_loader_new_with_type", unsafe extern "C" fn(*const libc::c_char, *mut *mut c_void) -> *mut c_void),
                write: sym!(lib, c"gdk_pixbuf_loader_write", unsafe extern "C" fn(*mut c_void, *const u8, usize, *mut *mut c_void) -> libc::c_int),
                close: sym!(lib, c"gdk_pixbuf_loader_close", unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> libc::c_int),
                get_pixbuf: sym!(lib, c"gdk_pixbuf_loader_get_pixbuf", unsafe extern "C" fn(*mut c_void) -> *mut c_void),
                get_width: sym!(lib, c"gdk_pixbuf_get_width", unsafe extern "C" fn(*const c_void) -> libc::c_int),
                get_height: sym!(lib, c"gdk_pixbuf_get_height", unsafe extern "C" fn(*const c_void) -> libc::c_int),
                get_rowstride: sym!(lib, c"gdk_pixbuf_get_rowstride", unsafe extern "C" fn(*const c_void) -> libc::c_int),
                get_n_channels: sym!(lib, c"gdk_pixbuf_get_n_channels", unsafe extern "C" fn(*const c_void) -> libc::c_int),
                get_bits_per_sample: sym!(lib, c"gdk_pixbuf_get_bits_per_sample", unsafe extern "C" fn(*const c_void) -> libc::c_int),
                get_pixels: sym!(lib, c"gdk_pixbuf_get_pixels", unsafe extern "C" fn(*const c_void) -> *const u8),
                unref: sym!(unref_h, c"g_object_unref", unsafe extern "C" fn(*mut c_void)),
                err_free,
            };
            Some(api)
        }
    }

    fn free_gerr(&self, gerr: &mut *mut c_void) {
        if !(*gerr).is_null() {
            if let Some(ef) = self.err_free {
                unsafe {
                    ef(*gerr);
                }
            }
            *gerr = std::ptr::null_mut();
        }
    }

    fn decode_jpeg(&self, bytes: &[u8], tag_ocean: bool) -> Option<EquirectTex> {
        unsafe {
            let mut gerr: *mut c_void = std::ptr::null_mut();
            let loader = (self.new_with_type)(c"jpeg".as_ptr(), &mut gerr);
            if loader.is_null() {
                self.free_gerr(&mut gerr);
                return None;
            }
            let ok_w = (self.write)(loader, bytes.as_ptr(), bytes.len(), &mut gerr);
            if ok_w == 0 {
                self.free_gerr(&mut gerr);
                let _ = (self.close)(loader, &mut gerr);
                self.free_gerr(&mut gerr);
                (self.unref)(loader);
                return None;
            }
            let ok_c = (self.close)(loader, &mut gerr);
            if ok_c == 0 {
                self.free_gerr(&mut gerr);
                (self.unref)(loader);
                return None;
            }
            let pb = (self.get_pixbuf)(loader);
            if pb.is_null() {
                (self.unref)(loader);
                return None;
            }
            let w = (self.get_width)(pb).max(0) as usize;
            let h = (self.get_height)(pb).max(0) as usize;
            let rs = (self.get_rowstride)(pb).max(0) as usize;
            let nc = (self.get_n_channels)(pb).max(0) as usize;
            let bps = (self.get_bits_per_sample)(pb);
            let ptr = (self.get_pixels)(pb);
            let out = if w > 0 && h > 0 && bps == 8 && (nc == 3 || nc == 4) && !ptr.is_null() {
                let valid_layout = w
                    .checked_mul(nc)
                    .filter(|&row_bytes| rs >= row_bytes)
                    .and_then(|row_bytes| {
                        (h - 1)
                            .checked_mul(rs)
                            .and_then(|rows_off| rows_off.checked_add(row_bytes))
                    })
                    .zip(w.checked_mul(h));
                if let Some((total, _)) = valid_layout {
                    let stride = w + 1;
                    let raw = std::slice::from_raw_parts(ptr, total);
                    let mut px = Vec::with_capacity(stride * h);
                    for y in 0..h {
                        let row = &raw[y * rs..y * rs + w * nc];
                        let row_start = px.len();
                        for x in 0..w {
                            let o = x * nc;
                            let (r, g, b) = (row[o], row[o + 1], row[o + 2]);
                            let tag = if tag_ocean {
                                if b > r.saturating_add(32) && r < 80 { 255 } else { 0 }
                            } else {
                                ((u16::from(r) * 54 + u16::from(g) * 183 + u16::from(b) * 19) >> 8) as u8
                            };
                            px.push([r, g, b, tag]);
                        }
                        px.push(px[row_start]);
                    }
                    Some(EquirectTex {
                        w,
                        h,
                        stride,
                        wf: w as f32,
                        hf: h as f32,
                        hf_max: (h as f32 - 1.000_01).max(0.0),
                        px,
                    })
                } else {
                    None
                }
            } else {
                None
            };
            (self.unref)(loader);
            out
        }
    }
}

fn decode_saturn_ring_png(bytes: &[u8]) -> Option<Vec<[f32; 4]>> {
    let mut dec = png::Decoder::new(std::io::Cursor::new(bytes));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let w = info.width as usize;
    if w == 0 || info.color_type != png::ColorType::Rgba {
        return None;
    }
    let strip = &buf[..w * 4];
    Some(
        strip
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| {
                let a = if p[3] < 12 { 0.0 } else { f32::from(p[3]) * (1.0 / 255.0) };
                [
                    (f32::from(p[0]) * 1.85).min(255.0),
                    (f32::from(p[1]) * 1.85).min(255.0),
                    (f32::from(p[2]) * 1.85).min(255.0),
                    a,
                ]
            })
            .collect(),
    )
}

/// Fill New Horizons' unmapped southern-winter shadow region seamlessly per column.
fn fill_pluto_southern_shadow(mut tex: EquirectTex) -> EquirectTex {
    let (w, h, s) = (tex.w, tex.h, tex.stride);
    let max_row_cap = (h * 70) / 100;
    for x in 0..w {
        let mut last_valid = h / 2;
        for y in (h * 45 / 100)..max_row_cap {
            let p = tex.px[y * s + x];
            if u16::from(p[0]) + u16::from(p[1]) + u16::from(p[2]) >= 42 {
                last_valid = y;
            } else {
                break;
            }
        }
        let anchor = last_valid.saturating_sub(3);
        let fill_px = tex.px[anchor * s + x];
        let warm_south = [
            ((u16::from(fill_px[0]) * 3 + 178) / 4) as u8,
            ((u16::from(fill_px[1]) * 3 + 154) / 4) as u8,
            ((u16::from(fill_px[2]) * 3 + 136) / 4) as u8,
            fill_px[3],
        ];
        for y in (anchor + 1)..h {
            let t = ((y - anchor) as f32 / (h - anchor).max(1) as f32).min(1.0);
            let src_y = anchor.saturating_sub(((y - anchor) / 2).min(12));
            let sp = tex.px[src_y * s + x];
            tex.px[y * s + x] = [
                (f32::from(sp[0]) * (1.0 - t * 0.6) + f32::from(warm_south[0]) * (t * 0.6)) as u8,
                (f32::from(sp[1]) * (1.0 - t * 0.6) + f32::from(warm_south[1]) * (t * 0.6)) as u8,
                (f32::from(sp[2]) * (1.0 - t * 0.6) + f32::from(warm_south[2]) * (t * 0.6)) as u8,
                sp[3],
            ];
        }
    }
    for y in 0..h {
        tex.px[y * s + w] = tex.px[y * s];
    }
    tex
}

struct SolarTextures {
    sun: EquirectTex,
    mercury: EquirectTex,
    venus: EquirectTex,
    earth: EquirectTex,
    earth_clouds: EquirectTex,
    moon: EquirectTex,
    mars: EquirectTex,
    jupiter: EquirectTex,
    saturn: EquirectTex,
    saturn_ring: Vec<[f32; 4]>,
    uranus: EquirectTex,
    neptune: EquirectTex,
    pluto: EquirectTex,
}

fn solar_textures() -> Option<&'static SolarTextures> {
    static CACHE: OnceLock<Option<SolarTextures>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let api = unsafe { GdkPixbufLoaderApi::load() }?;
            Some(SolarTextures {
                sun: api.decode_jpeg(TEX_SUN, false)?,
                mercury: api.decode_jpeg(TEX_MERCURY, false)?,
                venus: api.decode_jpeg(TEX_VENUS, false)?,
                earth: api.decode_jpeg(TEX_EARTH, true)?,
                earth_clouds: api.decode_jpeg(TEX_EARTH_CLOUDS, false)?,
                moon: api.decode_jpeg(TEX_MOON, false)?,
                mars: api.decode_jpeg(TEX_MARS, false)?,
                jupiter: api.decode_jpeg(TEX_JUPITER, false)?,
                saturn: api.decode_jpeg(TEX_SATURN, false)?,
                saturn_ring: decode_saturn_ring_png(TEX_SATURN_RING)?,
                uranus: api.decode_jpeg(TEX_URANUS, false)?,
                neptune: api.decode_jpeg(TEX_NEPTUNE, false)?,
                pluto: fill_pluto_southern_shadow(api.decode_jpeg(TEX_PLUTO, false)?),
            })
        })
        .as_ref()
}

const EARTH_TEX_W: usize = 256;
const EARTH_TEX_H: usize = 128;

fn point_in_poly(x: f32, y: f32, poly: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let mut j = poly.len() - 1;
    for (i, &(xi, yi)) in poly.iter().enumerate() {
        let (xj, yj) = poly[j];
        if ((yi > y) != (yj > y)) && (x < (xj - xi) * (y - yi) / (yj - yi) + xi) {
            inside = !inside;
        }
        j = i;
    }
    inside
}

const NORTH_AMERICA: &[(f32, f32)] = &[
    (-168.0, 65.0), (-162.0, 55.0), (-138.0, 59.0), (-125.0, 49.0), (-123.0, 38.0),
    (-115.0, 31.0), (-105.0, 20.0), (-92.0, 15.0), (-83.0, 9.0), (-78.0, 9.0),
    (-83.0, 15.0), (-87.0, 21.0), (-97.0, 22.0), (-96.0, 28.0), (-83.0, 29.0),
    (-81.0, 25.0), (-80.0, 32.0), (-75.0, 35.0), (-70.0, 42.0), (-65.0, 44.0),
    (-55.0, 47.0), (-57.0, 52.0), (-64.0, 59.0), (-78.0, 62.0), (-82.0, 68.0),
    (-96.0, 71.0), (-125.0, 71.0), (-156.0, 71.0),
];
const GREENLAND: &[(f32, f32)] = &[
    (-52.0, 60.0), (-42.0, 60.0), (-20.0, 70.0), (-18.0, 81.0), (-45.0, 83.0),
    (-70.0, 78.0), (-56.0, 70.0),
];
const SOUTH_AMERICA: &[(f32, f32)] = &[
    (-78.0, 9.0), (-72.0, 11.0), (-62.0, 10.0), (-50.0, 1.0), (-35.0, -6.0),
    (-39.0, -15.0), (-42.0, -23.0), (-53.0, -33.0), (-64.0, -42.0), (-68.0, -54.0),
    (-74.0, -53.0), (-74.0, -40.0), (-71.0, -30.0), (-70.0, -18.0), (-81.0, -5.0),
    (-79.0, 2.0),
];
const AFRICA: &[(f32, f32)] = &[
    (-17.0, 15.0), (-13.0, 28.0), (-6.0, 36.0), (10.0, 37.0), (11.0, 33.0),
    (25.0, 32.0), (33.0, 31.0), (43.0, 12.0), (51.0, 12.0), (41.0, -2.0),
    (40.0, -11.0), (35.0, -24.0), (28.0, -33.0), (18.0, -35.0), (14.0, -22.0),
    (12.0, -6.0), (9.0, 4.0), (2.0, 6.0), (-8.0, 5.0), (-16.0, 11.0),
];
const MADAGASCAR: &[(f32, f32)] = &[
    (44.0, -25.0), (47.0, -25.0), (50.0, -14.0), (49.0, -12.0), (44.0, -17.0),
];
const EUROPE: &[(f32, f32)] = &[
    (-9.0, 37.0), (-9.0, 43.0), (-2.0, 43.0), (-5.0, 48.0), (2.0, 51.0),
    (8.0, 54.0), (8.0, 57.0), (5.0, 61.0), (15.0, 69.0), (29.0, 71.0),
    (42.0, 67.0), (60.0, 68.0), (60.0, 48.0), (40.0, 46.0), (29.0, 41.0),
    (23.0, 37.0), (18.0, 40.0), (16.0, 38.0), (12.0, 44.0), (8.0, 44.0),
    (3.0, 42.0), (-5.0, 36.0),
];
const BRITAIN: &[(f32, f32)] = &[(-6.0, 50.0), (1.5, 51.0), (-2.0, 58.5), (-6.0, 57.0)];
const IRELAND: &[(f32, f32)] = &[(-10.0, 51.5), (-6.0, 52.0), (-6.0, 55.0), (-10.0, 54.0)];
const ASIA: &[(f32, f32)] = &[
    (27.0, 41.0), (36.0, 36.0), (35.0, 29.0), (43.0, 13.0), (59.0, 22.0),
    (56.0, 26.0), (50.0, 30.0), (62.0, 25.0), (68.0, 24.0), (77.0, 8.0),
    (81.0, 15.0), (90.0, 22.0), (98.0, 16.0), (104.0, 2.0), (105.0, 10.0),
    (109.0, 13.0), (108.0, 21.0), (121.0, 24.0), (122.0, 31.0), (119.0, 39.0),
    (126.0, 35.0), (129.0, 38.0), (135.0, 44.0), (141.0, 53.0), (156.0, 51.0),
    (163.0, 60.0), (179.0, 66.0), (160.0, 70.0), (110.0, 74.0), (72.0, 72.0),
    (60.0, 68.0), (60.0, 48.0), (44.0, 42.0), (40.0, 41.0),
];
const JAPAN: &[(f32, f32)] = &[
    (130.0, 31.0), (136.0, 34.0), (141.0, 38.0), (145.0, 44.0), (140.0, 42.0),
    (136.0, 37.0), (131.0, 34.0),
];
const SUMATRA: &[(f32, f32)] = &[(95.0, 5.0), (105.0, -6.0), (106.0, -3.0), (99.0, 3.0)];
const BORNEO: &[(f32, f32)] = &[(109.0, -3.0), (118.0, -3.0), (118.0, 6.0), (111.0, 2.0)];
const NEW_GUINEA: &[(f32, f32)] = &[
    (132.0, -2.0), (141.0, -3.0), (150.0, -10.0), (140.0, -8.0), (133.0, -4.0),
];
const AUSTRALIA: &[(f32, f32)] = &[
    (114.0, -22.0), (122.0, -17.0), (130.0, -12.0), (136.0, -12.0), (141.0, -11.0),
    (146.0, -18.0), (153.0, -27.0), (150.0, -37.0), (141.0, -38.0), (131.0, -32.0),
    (121.0, -34.0), (115.0, -34.0), (114.0, -26.0),
];
const NEW_ZEALAND: &[(f32, f32)] = &[
    (167.0, -46.0), (174.0, -41.0), (178.0, -37.0), (173.0, -35.0), (172.0, -41.0),
    (166.0, -45.0),
];

/// Equirectangular `[r, g, b, land_alpha]` Blue Marble texture built once from real world geography.
fn earth_texture() -> &'static [[f32; 4]] {
    static TEX: OnceLock<Vec<[f32; 4]>> = OnceLock::new();
    TEX.get_or_init(|| {
        let polys: [&[(f32, f32)]; 15] = [
            NORTH_AMERICA,
            GREENLAND,
            SOUTH_AMERICA,
            AFRICA,
            MADAGASCAR,
            EUROPE,
            BRITAIN,
            IRELAND,
            ASIA,
            JAPAN,
            SUMATRA,
            BORNEO,
            NEW_GUINEA,
            AUSTRALIA,
            NEW_ZEALAND,
        ];
        let mut land = vec![0.0f32; EARTH_TEX_W * EARTH_TEX_H];
        for y in 0..EARTH_TEX_H {
            let lat0 = 90.0 - (y as f32 + 0.5) * (180.0 / EARTH_TEX_H as f32);
            let (sl, cl) = lat0.to_radians().sin_cos();
            for x in 0..EARTH_TEX_W {
                let lon0 = -180.0 + (x as f32 + 0.5) * (360.0 / EARTH_TEX_W as f32);
                let (so, co) = lon0.to_radians().sin_cos();
                let sx = cl * co;
                let sy = cl * so;
                let sz = sl;
                // Organic coastal detail wobble (~1.6 deg) without breaking continent shapes.
                let w1 = (sx * 11.0 + sy * 9.0 + sz * 7.0).sin() * 1.4;
                let w2 = (sy * 13.0 - sz * 11.0).cos() * 1.1;
                let lon = (lon0 + w1).clamp(-179.9, 179.9);
                let lat = (lat0 + w2).clamp(-89.9, 89.9);
                let mut hit = lat <= -69.5 + 3.2 * (lon * 0.06).sin()
                    || point_in_poly(lon, lat, &[(-64.0, -70.0), (-56.0, -63.0), (-61.0, -63.0), (-67.0, -70.0)]);
                if !hit {
                    for poly in polys {
                        if point_in_poly(lon, lat, poly) {
                            hit = true;
                            break;
                        }
                    }
                }
                land[y * EARTH_TEX_W + x] = if hit { 1.0 } else { 0.0 };
            }
        }
        // Smooth coastline mask for crisp AA coastlines & shallow continental shelves.
        let mut shelf = vec![0.0f32; EARTH_TEX_W * EARTH_TEX_H];
        for y in 0..EARTH_TEX_H {
            for x in 0..EARTH_TEX_W {
                let mut sum = 0.0f32;
                let mut wt = 0.0f32;
                for dy in -2i32..=2 {
                    let yy = (y as i32 + dy).clamp(0, EARTH_TEX_H as i32 - 1) as usize;
                    for dx in -2i32..=2 {
                        let xx = (x as i32 + dx).rem_euclid(EARTH_TEX_W as i32) as usize;
                        let w = if dx == 0 && dy == 0 { 4.0 } else if dx.abs() + dy.abs() <= 2 { 1.5 } else { 0.6 };
                        sum += land[yy * EARTH_TEX_W + xx] * w;
                        wt += w;
                    }
                }
                shelf[y * EARTH_TEX_W + x] = sum / wt;
            }
        }

        let mut out = vec![[0.0f32; 4]; EARTH_TEX_W * EARTH_TEX_H];
        for y in 0..EARTH_TEX_H {
            let lat = 90.0 - (y as f32 + 0.5) * (180.0 / EARTH_TEX_H as f32);
            let (sl, cl) = lat.to_radians().sin_cos();
            for x in 0..EARTH_TEX_W {
                let lon = -180.0 + (x as f32 + 0.5) * (360.0 / EARTH_TEX_W as f32);
                let (so, co) = lon.to_radians().sin_cos();
                let n = sph_fbm(cl * co * 2.4, cl * so * 2.4, sl * 2.4);
                let idx = y * EARTH_TEX_W + x;
                let is_land = land[idx];
                let sh = shelf[idx];

                let deep_ocean = hex(0x0f3b74);
                let mid_ocean = hex(0x164e94);
                let coastal = hex(0x216db4);
                let sea = mix(mix(deep_ocean, mid_ocean, n * 0.55), coastal, smoothstep(0.08, 0.55, sh));

                // Real global desert belts: Sahara/Arabia, Central Asia/Gobi, Outback, SW North America, Atacama/Namib
                let sahara = smoothstep(11.0, 18.0, lat) * (1.0 - smoothstep(29.0, 36.0, lat))
                    * smoothstep(-18.0, -10.0, lon) * (1.0 - smoothstep(52.0, 62.0, lon));
                let central_asia = smoothstep(33.0, 40.0, lat) * (1.0 - smoothstep(46.0, 52.0, lat))
                    * smoothstep(52.0, 60.0, lon) * (1.0 - smoothstep(104.0, 114.0, lon));
                let outback = smoothstep(-31.0, -26.0, lat) * (1.0 - smoothstep(-20.0, -15.0, lat))
                    * smoothstep(116.0, 122.0, lon) * (1.0 - smoothstep(140.0, 145.0, lon));
                let sw_na = smoothstep(22.0, 28.0, lat) * (1.0 - smoothstep(37.0, 43.0, lat))
                    * smoothstep(-119.0, -113.0, lon) * (1.0 - smoothstep(-103.0, -98.0, lon));
                let arid = (sahara + central_asia * 0.85 + outback * 0.90 + sw_na * 0.78).clamp(0.0, 1.0);

                let rainforest = hex(0x255a2c);
                let temperate = hex(0x3b6d39);
                let steppe = hex(0x6d7946);
                let desert = hex(0xc7aa74);
                let ice = hex(0xedf4fb);

                let veg = mix(rainforest, mix(temperate, steppe, smoothstep(0.45, 0.78, n)), smoothstep(8.0, 32.0, lat.abs()));
                let mut terrain = mix(veg, desert, arid * (0.78 + 0.22 * n));
                let polar_ice = smoothstep(66.0, 74.0, lat.abs() + (n - 0.5) * 8.0)
                    .max(if lat < -64.0 { 1.0 } else { 0.0 })
                    .max(if point_in_poly(lon, lat, GREENLAND) { 0.92 } else { 0.0 });
                terrain = mix(terrain, ice, polar_ice);

                // Also place Arctic sea ice pack near pole.
                let arctic_sea = smoothstep(78.0, 84.0, lat + (n - 0.5) * 6.0);
                let sea_final = mix(sea, ice, arctic_sea * 0.88);
                let land_blend = (is_land * 0.75 + smoothstep(0.35, 0.75, sh) * 0.25).clamp(0.0, 1.0);
                let rgb = mix(sea_final, terrain, land_blend);
                out[idx] = [rgb[0], rgb[1], rgb[2], land_blend];
            }
        }
        out
    })
}

#[inline(always)]
fn sample_earth_tex(bx: f32, by: f32, bz: f32) -> (Rgb, f32) {
    let tex = earth_texture();
    let lon = by.atan2(bx); // -PI..+PI
    let lat = bz.clamp(-1.0, 1.0).asin(); // -PI/2..+PI/2
    let u = (lon * (1.0 / TAU) + 0.5) * EARTH_TEX_W as f32 - 0.5;
    let v = (0.5 - lat * (1.0 / std::f32::consts::PI)) * EARTH_TEX_H as f32 - 0.5;
    let x0 = (u.floor() as i32).rem_euclid(EARTH_TEX_W as i32) as usize;
    let x1 = (x0 + 1) % EARTH_TEX_W;
    let y0 = (v.floor() as i32).clamp(0, EARTH_TEX_H as i32 - 1) as usize;
    let y1 = (y0 + 1).min(EARTH_TEX_H - 1);
    let tx = u - u.floor();
    let ty = (v - v.floor()).clamp(0.0, 1.0);

    let p00 = tex[y0 * EARTH_TEX_W + x0];
    let p10 = tex[y0 * EARTH_TEX_W + x1];
    let p01 = tex[y1 * EARTH_TEX_W + x0];
    let p11 = tex[y1 * EARTH_TEX_W + x1];

    let lerp4 = |k: usize| {
        let top = p00[k] + (p10[k] - p00[k]) * tx;
        let bot = p01[k] + (p11[k] - p01[k]) * tx;
        top + (bot - top) * ty
    };
    ([lerp4(0), lerp4(1), lerp4(2)], lerp4(3))
}

const JUPITER_LUT_N: usize = 256;

/// Hubble-matched Jupiter zonal band profile indexed smoothly by latitude `bz`.
fn jupiter_lat_lut() -> &'static [Rgb] {
    static LUT: OnceLock<Vec<Rgb>> = OnceLock::new();
    LUT.get_or_init(|| {
        let butter_ez = hex(0xf5cf8e);
        let cream_ez = hex(0xf6e6c9);
        let neb_salmon = hex(0xb85e42);
        let neb_dark = hex(0x9a4932);
        let cool_white = hex(0xf2efe9);
        let seb_rose = hex(0xd1ab92);
        let seb_pale = hex(0xe8d9c8);
        let stb_taupe = hex(0xb6a492);
        let ntb_taupe = hex(0xb58d70);
        let polar_hood = hex(0x7c7268);

        let band = |lat: f32| -> Rgb {
            let a = lat.abs();
            if a < 7.0 {
                // Warm creamy-butter-gold Equatorial Zone
                let edge = smoothstep(4.5, 7.0, a);
                mix(butter_ez, cream_ez, edge * 0.65)
            } else if (7.0..17.0).contains(&lat) {
                // Prominent warm salmon-sienna North Equatorial Belt
                let env = smoothstep(6.6, 8.5, lat) * (1.0 - smoothstep(15.2, 17.2, lat));
                let core = smoothstep(9.0, 12.0, lat) * (1.0 - smoothstep(13.0, 15.5, lat));
                let neb_col = mix(neb_salmon, neb_dark, core * 0.45);
                mix(cream_ez, neb_col, env)
            } else if (-17.5..=-7.0).contains(&lat) {
                // Paler dusty rose-taupe South Equatorial Belt with creamy central rift
                let env = smoothstep(-6.6, -8.4, lat) * (1.0 - smoothstep(-15.5, -17.8, lat));
                let rift = smoothstep(-10.0, -11.5, lat) * (1.0 - smoothstep(-12.5, -14.0, lat));
                let seb_col = mix(seb_rose, seb_pale, rift * 0.72);
                mix(cream_ez, seb_col, env)
            } else if (-28.5..-17.5).contains(&lat) {
                // Bright luminous alabaster-white South Tropical Zone (frames the Great Red Spot!)
                mix(seb_pale, cool_white, smoothstep(-17.5, -20.5, lat))
            } else if (17.0..25.5).contains(&lat) {
                // Crisp creamy-white North Tropical Zone
                mix(cream_ez, cool_white, 0.55)
            } else if (25.5..33.0).contains(&lat) {
                // North Temperate Belt
                let env = smoothstep(25.0, 27.2, lat) * (1.0 - smoothstep(31.2, 33.4, lat));
                mix(cool_white, ntb_taupe, env)
            } else if (-36.0..=-28.5).contains(&lat) {
                // South Temperate Belt
                let env = smoothstep(-28.0, -30.2, lat) * (1.0 - smoothstep(-34.2, -36.5, lat));
                mix(cool_white, stb_taupe, env)
            } else if a < 58.0 {
                // Fine alternating high-temperate taupe & cream ribbons
                let rib = ((a - 36.0) * 0.75).sin() * 0.5 + 0.5;
                mix(stb_taupe, seb_pale, rib * 0.68)
            } else {
                // Muted slate-taupe polar hoods
                mix(stb_taupe, polar_hood, smoothstep(56.0, 74.0, a))
            }
        };

        (0..JUPITER_LUT_N)
            .map(|i| {
                let bz = ((i as f32 / (JUPITER_LUT_N - 1) as f32) * 2.0 - 1.0).clamp(-1.0, 1.0);
                band(bz.asin().to_degrees())
            })
            .collect()
    })
}

#[inline(always)]
fn sample_jupiter_band(bz_warped: f32) -> Rgb {
    let lut = jupiter_lat_lut();
    let f = ((bz_warped.clamp(-1.0, 1.0) * 0.5 + 0.5) * (JUPITER_LUT_N - 1) as f32).clamp(0.0, (JUPITER_LUT_N - 1) as f32);
    let i0 = (f as usize).min(JUPITER_LUT_N - 2);
    mix(lut[i0], lut[i0 + 1], f - i0 as f32)
}

#[cold]
fn eval_sun_procedural(bx: f32, by: f32, bz: f32, limb: f32, plasma_t: f32) -> Rgb {
    let cell1 = (bx * 18.0 + (by * 15.0 + plasma_t * 1.4).sin()).sin()
        * (bz * 17.5 - (bx * 14.5 - plasma_t * 1.1).cos()).cos();
    let cell2 = ((bx * 31.0 - bz * 26.0 + plasma_t * 1.9).sin()
        + (by * 29.0 + bx * 24.0 - plasma_t * 1.6).cos())
        * 0.5;
    let gran = (0.52 + 0.30 * cell1 + 0.18 * cell2).clamp(0.0, 1.0);

    let core_white = hex(0xfffde8);
    let solar_gold = hex(0xffd24a);
    let molten_orange = hex(0xff7414);
    let deep_rim = hex(0xe03b06);

    let base = if limb > 0.55 {
        mix(solar_gold, core_white, (limb - 0.55) / 0.45)
    } else if limb > 0.22 {
        mix(molten_orange, solar_gold, (limb - 0.22) / 0.33)
    } else {
        mix(deep_rim, molten_orange, limb / 0.22)
    };
    let flare_boost = 0.90 + 0.18 * gran;
    [
        (base[0] * flare_boost).min(255.0),
        (base[1] * (0.88 + 0.20 * gran)).min(255.0),
        (base[2] * (0.84 + 0.22 * gran)).min(255.0),
    ]
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn eval_sun_textured(
    dx: f32,
    dy: f32,
    dz: f32,
    u: Vec3,
    v: Vec3,
    n: Vec3,
    pt14: f32,
    pt11: f32,
    tex: &EquirectTex,
) -> Rgb {
    let bx = dx * u[0] + dy * u[1] + dz * u[2];
    let by = dx * v[0] + dy * v[1] + dz * v[2];
    let bz = dx * n[0] + dy * n[1] + dz * n[2];

    let mu = dz.clamp(0.0, 1.0);
    let limb = mu.sqrt() * (0.86 + 0.14 * mu);
    let sun_rgb = tex.sample_dir_rgb(bx, by, bz);
    let shimmer = 0.94 + 0.06 * fast_sin(bx * 14.0 + pt14) * fast_cos(bz * 13.0 - pt11);
    let center_boost = mu * mu * mu;
    let warm_core = mix(sun_rgb, hex(0xfffce8), center_boost * 0.42);
    let limb_tinted = mix(hex(0xe84808), warm_core, limb);
    [
        (limb_tinted[0] * shimmer).min(255.0),
        (limb_tinted[1] * shimmer).min(255.0),
        (limb_tinted[2] * shimmer).min(255.0),
    ]
}

#[inline(always)]
fn eval_heart_mask(bx: f32, by: f32, bz: f32) -> f32 {
    // Tombaugh Regio centered near (+14 deg lat, 0 deg lon) on Pluto's rotating sphere.
    let dot_center = bx * 0.970 + bz * 0.242;
    if dot_center <= 0.42 {
        return 0.0;
    }
    let u = by / 0.31;
    let v = (-0.242 * bx + 0.970 * bz) / 0.31 + 0.10;
    let lobe = u.abs().sqrt() * 0.65;
    let f2 = (u * 1.12) * (u * 1.12) + (v * 1.18 - lobe) * (v * 1.18 - lobe);
    smoothstep(1.02, 0.52, f2)
}

#[inline(always)]
fn eval_grs_mask(bx: f32, by: f32, bz: f32) -> (f32, f32, f32, f32) {
    // Iconic Hubble Great Red Spot nestled at lat = -0.32 rad (-18.3 deg), lon = 0 deg.
    let dot_center = bx * 0.949 - bz * 0.315;
    if dot_center <= 0.45 {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let du = by / 0.40;
    let dv = (bx * 0.315 + bz * 0.949) / 0.215;
    let q2 = du * du + dv * dv;
    if q2 >= 1.95 {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let q = q2.sqrt();
    let collar = smoothstep(1.38, 0.96, q) * (1.0 - smoothstep(0.96, 0.78, q));
    let vortex = smoothstep(0.96, 0.64, q);
    let ring = smoothstep(0.84, 0.60, q) * (1.0 - smoothstep(0.60, 0.34, q));
    let swirl = 0.5 + 0.5 * (du * 6.0 - dv * 7.0 + q * 10.0).sin();
    (vortex, collar, ring, swirl)
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn apply_planet_lighting(
    albedo: Rgb,
    ndotl: f32,
    dz: f32,
    atmo_col: Rgb,
    tw_col: Rgb,
    atmo_strength: f32,
    ring_shadow: f32,
    amb_rgb: Rgb,
    wrap: f32,
    inv_wrap: f32,
    night_glow: Rgb,
    spec255: f32,
) -> Rgb {
    let raw_diff = ((ndotl + wrap) * inv_wrap).clamp(0.0, 1.0);
    let diff = raw_diff * (1.12 - 0.12 * raw_diff) * ring_shadow;

    let mut out = [
        albedo[0] * (diff + amb_rgb[0]) + night_glow[0] + spec255,
        albedo[1] * (diff + amb_rgb[1]) + night_glow[1] + spec255,
        albedo[2] * (diff + amb_rgb[2]) + night_glow[2] + spec255,
    ];
    if atmo_strength > 0.05 {
        if ndotl > -0.14 && ndotl < 0.24 {
            let twilight = smoothstep(-0.14, 0.04, ndotl) * (1.0 - smoothstep(0.04, 0.24, ndotl)) * atmo_strength;
            if twilight > 0.005 {
                out = mix(out, tw_col, (twilight * 0.22).min(0.35));
            }
        }
        let t_rim = (1.0 - dz.clamp(0.0, 1.0)).max(0.0);
        if t_rim > 0.10 && ndotl > -0.22 {
            let limb = t_rim * t_rim * t_rim.sqrt() * smoothstep(-0.22, 0.35, ndotl) * atmo_strength;
            if limb > 0.004 {
                out = screen(out, palette::scale(atmo_col, limb * 0.72));
            }
        }
    }
    out.map(|c| c.clamp(0.0, 255.0))
}

#[cold]
#[allow(clippy::too_many_arguments)]
fn eval_procedural_planet(
    kind: PlanetKind,
    dx: f32,
    dy: f32,
    dz: f32,
    bx: f32,
    by: f32,
    bz: f32,
    ndotl: f32,
    half_cam: Vec3,
    cu_cam: Vec3,
    cv_cam: Vec3,
) -> (Rgb, Rgb, f32) {
    let mut night_glow = [0.0f32; 3];
    let mut spec_boost = 0.0f32;
    let albedo = match kind {
        PlanetKind::Mercury => {
            let terrain = sph_fbm(bx * 1.9, by * 1.9, bz * 1.9);
            let cr = (bx * 11.5 + (by * 9.0).sin()).sin() * (bz * 10.5 + (bx * 8.0).cos()).cos();
            let mare = mix(hex(0x706c68), hex(0xaea9a3), terrain);
            if cr > 0.56 {
                mix(mare, hex(0xcac6c0), (cr - 0.56) * 1.6)
            } else if cr < -0.52 {
                mix(mare, hex(0x5b5854), (-cr - 0.52) * 1.4)
            } else {
                mare
            }
        }
        PlanetKind::Venus => {
            let swirl = (bx * 3.0 + (bz * bz) * 3.4 + (by * 2.5).sin()).sin() * 0.5 + 0.5;
            let bands = (bz * 5.2 + (bx * 2.4 - by * 2.1).cos() * 0.55).sin() * 0.5 + 0.5;
            let c1 = mix(hex(0xd6b87a), hex(0xe8d5a7), swirl);
            mix(c1, hex(0xf2e5c2), bands * 0.65)
        }
        PlanetKind::Earth => {
            let (tex_rgb, land_alpha) = sample_earth_tex(bx, by, bz);
            if land_alpha < 0.45 {
                let hdot = (dx * half_cam[0] + dy * half_cam[1] + dz * half_cam[2]).max(0.0);
                let h4 = hdot * hdot * hdot * hdot;
                spec_boost = h4 * h4 * 0.30 * smoothstep(0.0, 0.25, ndotl);
            }
            let cbx = dx * cu_cam[0] + dy * cu_cam[1] + dz * cu_cam[2];
            let cby = dx * cv_cam[0] + dy * cv_cam[1] + dz * cv_cam[2];
            let cn = sph_fbm(cbx * 2.2 - 0.6, cby * 2.2 + 0.5, bz * 2.5)
                + (cbx * 5.2 + bz * 7.0 + cby * 3.4).sin() * 0.105;
            let cloud = smoothstep(0.57, 0.80, cn);
            if ndotl < 0.06 && land_alpha >= 0.52 && bz.abs() < 0.68 && cloud < 0.62 {
                let c1 = (bx * 27.0 + by * 19.0).sin() * (bz * 23.0 - bx * 17.0).cos();
                let c2 = (by * 41.0 - bz * 37.0).sin() * (bx * 33.0 + bz * 29.0).cos();
                let city = smoothstep(0.60, 0.90, c1 * c2 * 1.7) * smoothstep(0.06, -0.18, ndotl);
                night_glow = palette::scale(hex(0xffbe52), city * 0.62);
            }
            mix(tex_rgb, hex(0xf6f9fd), cloud * 0.70)
        }
        PlanetKind::Mars => {
            let mare = sph_fbm(bx * 1.7 - 0.45, by * 1.7 + 0.30, bz * 1.6);
            let dust = mix(hex(0xc25b32), hex(0xdb7b48), smoothstep(0.45, 0.78, mare));
            let basalt = if mare < 0.44 && bz.abs() < 0.68 {
                mix(hex(0x884229), dust, smoothstep(0.28, 0.44, mare))
            } else {
                dust
            };
            let polar = smoothstep(0.83, 0.90, bz.abs() + 0.05 * (bx * 5.0 + by * 4.0).sin());
            mix(basalt, hex(0xf2f4f9), polar)
        }
        PlanetKind::Jupiter => {
            let eddy = 0.024 * (bx * 8.0 + bz * 16.0).sin() * (by * 6.5).cos()
                + 0.012 * (bx * 16.0 - by * 13.0 + bz * 9.0).sin();
            let mut band = sample_jupiter_band(bz + eddy);
            let festoon = smoothstep(0.76, 0.96, (bx * 9.0 + by * 10.0 + bz * 22.0).sin())
                * (1.0 - smoothstep(0.01, 0.07, (bz - 0.095).abs()));
            band = mix(band, hex(0xa2aebc), festoon * 0.28);
            let oval1 = smoothstep(0.968, 0.990, bx * 0.80 - by * 0.28 - bz * 0.53);
            let oval2 = smoothstep(0.972, 0.992, bx * 0.72 + by * 0.44 - bz * 0.54);
            band = mix(band, hex(0xf6f3ee), (oval1 + oval2).min(1.0) * 0.90);
            let (vortex, collar, ring, swirl) = eval_grs_mask(bx, by, bz);
            band = mix(band, hex(0xf7f4ef), collar * 0.92);
            let grs_core = mix(hex(0xd84e1a), hex(0xea6f24), swirl * 0.62);
            let grs = mix(grs_core, hex(0xf4943e), ring * 0.65);
            mix(band, grs, vortex * 0.98)
        }
        PlanetKind::Saturn => {
            let lat = bz + 0.012 * (bx * 4.5 + bz * 8.5).sin();
            let b1 = (lat * 12.0).sin() * 0.5 + 0.5;
            let b2 = (lat * 21.0 + 1.1).cos() * 0.5 + 0.5;
            let band = mix(hex(0xcbb077), hex(0xe7d6a5), b1 * 0.70 + b2 * 0.30);
            let polar = smoothstep(0.77, 0.93, bz.abs());
            mix(band, hex(0x9a947e), polar * 0.58)
        }
        PlanetKind::Uranus => {
            let lat_band = (bz * 6.5).cos() * 0.5 + 0.5;
            let polar_cap = smoothstep(0.68, 0.92, bz.abs());
            let base = mix(hex(0x6ecad4), hex(0x92dfe6), lat_band * 0.58);
            mix(base, hex(0xbaf0f4), polar_cap * 0.50)
        }
        PlanetKind::Neptune => {
            let bands = (bz * 9.5 + 0.22 * (bx * 4.0).sin()).sin() * 0.5 + 0.5;
            let storm = (bx * 4.5 + bz * 14.0).sin() * (by * 5.2 - bz * 7.5).cos();
            let streaks = smoothstep(0.66, 0.93, storm) * (1.0 - smoothstep(0.72, 0.95, bz.abs()));
            let dark_spot = smoothstep(0.78, 0.94, bx * 0.94 - bz * 0.34) * smoothstep(0.28, 0.0, by.abs());
            let mut base = mix(hex(0x224ec2), hex(0x366ee8), bands * 0.72);
            base = mix(base, hex(0x16348c), dark_spot * 0.48);
            mix(base, hex(0xd4eaff), streaks * 0.75)
        }
        PlanetKind::Pluto => {
            let patch = sph_fbm(bx * 2.1 + 0.4, by * 2.1 - 0.3, bz * 2.1);
            let cthulhu = smoothstep(0.54, 0.24, patch) * (1.0 - smoothstep(0.18, 0.48, bz.abs()));
            let frost = mix(hex(0xa8917d), hex(0xd1bc9e), smoothstep(0.45, 0.80, patch));
            let terrain = mix(frost, hex(0x754d3e), cthulhu * 0.78);
            let heart = eval_heart_mask(bx, by, bz);
            mix(terrain, hex(0xf3ebe1), heart * 0.92)
        }
        PlanetKind::Moon(style) => {
            let n = sph_fbm(bx * 2.4, by * 2.4, bz * 2.4);
            match style {
                MoonStyle::Luna => mix(hex(0x90949c), hex(0xd6d9df), n),
                MoonStyle::Io => mix(hex(0xc9923a), hex(0xf0da78), n),
                MoonStyle::Europa => mix(hex(0xbcb5aa), hex(0xeeeae2), n),
                MoonStyle::Ganymede => mix(hex(0x827c74), hex(0xc2bbb0), n),
                MoonStyle::Titan => mix(hex(0xc98c44), hex(0xebb972), n),
                MoonStyle::Charon => mix(hex(0x7f848d), hex(0xbac0ca), n),
            }
        }
    };
    (albedo, night_glow, spec_boost)
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn shade_planet_pixel(
    kind: PlanetKind,
    dx: f32,
    dy: f32,
    dz: f32,
    l_cam: Vec3,
    half_cam: Vec3,
    u_cam: Vec3,
    v_cam: Vec3,
    n_cam: Vec3,
    cu_cam: Vec3,
    cv_cam: Vec3,
    atmo_col: Rgb,
    tw_col: Rgb,
    atmo_strength: f32,
    ring_shadow: f32,
    amb_rgb: Rgb,
    wrap: f32,
    inv_wrap: f32,
    textures: Option<&SolarTextures>,
) -> Rgb {
    let bx = dx * u_cam[0] + dy * u_cam[1] + dz * u_cam[2];
    let by = dx * v_cam[0] + dy * v_cam[1] + dz * v_cam[2];
    let bz = dx * n_cam[0] + dy * n_cam[1] + dz * n_cam[2];

    let ndotl = dx * l_cam[0] + dy * l_cam[1] + dz * l_cam[2];
    let mut night_glow = [0.0f32; 3];
    let mut spec_boost = 0.0f32;

    let albedo = if let Some(tex) = textures {
        match kind {
            PlanetKind::Mercury => tex.mercury.sample_dir_rgb(bx, by, bz),
            PlanetKind::Venus => tex.venus.sample_dir_rgb(bx, by, bz),
            PlanetKind::Earth => {
                let (earth_rgb, ocean_tag) = tex.earth.sample_dir(bx, by, bz);
                let cbx = dx * cu_cam[0] + dy * cu_cam[1] + dz * cu_cam[2];
                let cby = dx * cv_cam[0] + dy * cv_cam[1] + dz * cv_cam[2];
                let cloud_lum = tex.earth_clouds.sample_dir_tag(cbx, cby, bz);
                let cloud = ((cloud_lum - 0.10) * 1.15).clamp(0.0, 0.88);
                if ocean_tag > 0.45 && cloud < 0.65 {
                    let hdot = (dx * half_cam[0] + dy * half_cam[1] + dz * half_cam[2]).max(0.0);
                    let h2 = hdot * hdot;
                    let h4 = h2 * h2;
                    spec_boost = h4 * h4 * 0.28 * smoothstep(0.0, 0.25, ndotl);
                }
                if ndotl < 0.06 && ocean_tag < 0.45 && bz.abs() < 0.68 && cloud < 0.55 {
                    let c1 = fast_sin(bx * 27.0 + by * 19.0) * fast_cos(bz * 23.0 - bx * 17.0);
                    let c2 = fast_sin(by * 41.0 - bz * 37.0) * fast_cos(bx * 33.0 + bz * 29.0);
                    let city = smoothstep(0.60, 0.90, c1 * c2 * 1.7) * smoothstep(0.06, -0.18, ndotl);
                    night_glow = palette::scale(hex(0xffbe52), city * 0.60);
                }
                mix(earth_rgb, hex(0xf6f9fd), cloud * 0.80)
            }
            PlanetKind::Mars => tex.mars.sample_dir_rgb(bx, by, bz),
            PlanetKind::Jupiter => tex.jupiter.sample_dir_rgb(bx, by, bz),
            PlanetKind::Saturn => tex.saturn.sample_dir_rgb(bx, by, bz),
            PlanetKind::Uranus => tex.uranus.sample_dir_rgb(bx, by, bz),
            PlanetKind::Neptune => tex.neptune.sample_dir_rgb(bx, by, bz),
            PlanetKind::Pluto => tex.pluto.sample_dir_rgb(bx, by, bz),
            PlanetKind::Moon(style) => {
                let m_rgb = tex.moon.sample_dir_rgb(bx, by, bz);
                match style {
                    MoonStyle::Luna => m_rgb,
                    MoonStyle::Io => mix(m_rgb, hex(0xf2cb58), 0.72),
                    MoonStyle::Europa => mix(m_rgb, hex(0xf0ece2), 0.55),
                    MoonStyle::Ganymede => mix(m_rgb, hex(0xb6afa3), 0.42),
                    MoonStyle::Titan => mix(m_rgb, hex(0xe3a858), 0.75),
                    MoonStyle::Charon => mix(m_rgb, hex(0xb0b5bf), 0.35),
                }
            }
        }
    } else {
        let (a, ng, sb) = eval_procedural_planet(kind, dx, dy, dz, bx, by, bz, ndotl, half_cam, cu_cam, cv_cam);
        night_glow = ng;
        spec_boost = sb;
        a
    };

    apply_planet_lighting(
        albedo,
        ndotl,
        dz,
        atmo_col,
        tw_col,
        atmo_strength,
        ring_shadow,
        amb_rgb,
        wrap,
        inv_wrap,
        night_glow,
        255.0 * spec_boost,
    )
}

#[inline(always)]
fn saturn_ring_sample(r: f32, px_w: f32, is_saturn: bool, saturn_strip: Option<&[[f32; 4]]>) -> (Rgb, f32) {
    if !is_saturn {
        let cov = smoothstep(1.48 - px_w, 1.48 + px_w, r) * (1.0 - smoothstep(1.72 - px_w, 1.72 + px_w, r));
        return (hex(0xa8eaf5), cov * 0.36);
    }
    let outer_edge = 1.0 - smoothstep(2.26 - px_w, 2.26 + px_w, r);
    let inner_edge = smoothstep(1.26 - px_w, 1.26 + px_w, r);
    let edge = inner_edge * outer_edge;
    if edge <= 0.002 {
        return ([0.0; 3], 0.0);
    }
    if let Some(strip) = saturn_strip {
        let u = ((r - 1.26) * (1.0 / (2.30 - 1.26))).clamp(0.0, 0.942);
        let f = u * (strip.len() - 1) as f32;
        let i0 = (f as usize).min(strip.len() - 2);
        let t = f - i0 as f32;
        let p0 = strip[i0];
        let p1 = strip[i0 + 1];
        let col = [
            p0[0] + (p1[0] - p0[0]) * t,
            p0[1] + (p1[1] - p0[1]) * t,
            p0[2] + (p1[2] - p0[2]) * t,
        ];
        let a = (p0[3] + (p1[3] - p0[3]) * t) * edge;
        return (col, a.clamp(0.0, 0.96));
    }
    let ringlets = 0.90 + 0.10 * (r * 78.0).sin();
    // C-ring (1.28..1.50), B-ring (1.50..1.89), Cassini Division (1.89..1.98), A-ring (1.98..2.24)
    let (col, base_a) = if r < 1.50 {
        (hex(0xb99d74), 0.24)
    } else if r < 1.89 {
        (mix(hex(0xe2cba0), hex(0xf7ebd2), ((r - 1.50) / 0.39).clamp(0.0, 1.0)), 0.86)
    } else if r < 1.98 {
        let cd = smoothstep(1.89 - px_w, 1.89 + px_w, r) * (1.0 - smoothstep(1.98 - px_w, 1.98 + px_w, r));
        (hex(0x9b8668), 0.82 * (1.0 - cd * 0.92))
    } else {
        let encke = smoothstep(2.145 - px_w, 2.145 + px_w, r) * (1.0 - smoothstep(2.17 - px_w, 2.17 + px_w, r));
        (hex(0xd8ccb4), 0.62 * (1.0 - encke * 0.55))
    };
    (col, (base_a * ringlets * edge).clamp(0.0, 0.95))
}

#[inline(always)]
fn saturn_ring_shadow_opacity(r: f32) -> f32 {
    if !(1.22..=2.30).contains(&r) {
        return 0.0;
    }
    let outer = 1.0 - smoothstep(2.20, 2.28, r);
    let inner = smoothstep(1.24, 1.32, r);
    let c_to_b = smoothstep(1.46, 1.54, r);
    let cassini = smoothstep(1.86, 1.90, r) * (1.0 - smoothstep(1.96, 2.00, r));
    let b_to_a = smoothstep(1.94, 2.02, r);
    let base = 0.18 + (0.60 - 0.18) * c_to_b * (1.0 - b_to_a) + (0.42 - 0.18) * b_to_a;
    (base * (1.0 - 0.88 * cassini) * inner * outer).clamp(0.0, 0.72)
}

// ---------------------------------------------------------------------------
// Tile-Binned Scene Primitives
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum SolarPrim {
    StarDot {
        cx: f32,
        cy: f32,
        r: f32,
        core_col: Rgb,
        halo_col: Rgb,
        alpha: f32,
        flare: f32,
    },
    OrbitSeg {
        ax: f32,
        ay: f32,
        bx: f32,
        by: f32,
        hw: f32,
        c0: Rgb,
        c1: Rgb,
        a0: f32,
        a1: f32,
    },
    Asteroid {
        cx: f32,
        cy: f32,
        r: f32,
        lit_col: Rgb,
        dark_col: Rgb,
        lx: f32,
        ly: f32,
        seed: f32,
    },
    SunCorona {
        cx: f32,
        cy: f32,
        r_px: f32,
        corona_col: Rgb,
        plasma_t: f32,
    },
    SunDisk {
        cx: f32,
        cy: f32,
        r_px: f32,
        u_cam: Vec3,
        v_cam: Vec3,
        n_cam: Vec3,
        plasma_t: f32,
    },
    Planet {
        kind: PlanetKind,
        cx: f32,
        cy: f32,
        r_px: f32,
        l_cam: Vec3,
        half_cam: Vec3,
        u_cam: Vec3,
        v_cam: Vec3,
        n_cam: Vec3,
        cu_cam: Vec3,
        cv_cam: Vec3,
        atmo_col: Rgb,
        atmo_strength: f32,
        ring: Option<RingSpec>,
    },
}

impl SolarPrim {
    fn aabb(&self, w: u32, h: u32) -> Option<DirtyRect> {
        let (x0, y0, x1, y1) = match *self {
            SolarPrim::StarDot { cx, cy, r, flare, .. } => {
                let e = (r * 2.4).max(flare) + 1.5;
                (cx - e, cy - e, cx + e, cy + e)
            }
            SolarPrim::OrbitSeg { ax, ay, bx, by, hw, .. } => {
                let pad = hw + 1.8;
                (ax.min(bx) - pad, ay.min(by) - pad, ax.max(bx) + pad, ay.max(by) + pad)
            }
            SolarPrim::Asteroid { cx, cy, r, .. } => {
                let e = r * 1.32 + 1.5;
                (cx - e, cy - e, cx + e, cy + e)
            }
            SolarPrim::SunCorona { cx, cy, r_px, .. } => {
                let e = r_px * 2.65 + 2.0;
                (cx - e, cy - e, cx + e, cy + e)
            }
            SolarPrim::SunDisk { cx, cy, r_px, .. } => {
                let e = r_px * 1.04 + 2.0;
                (cx - e, cy - e, cx + e, cy + e)
            }
            SolarPrim::Planet { cx, cy, r_px, ring, atmo_strength, .. } => {
                let mult = match ring {
                    Some(rg) => rg.outer + 0.08,
                    None if atmo_strength > 0.05 => 1.22,
                    None => 1.04,
                };
                let e = r_px * mult + 2.0;
                (cx - e, cy - e, cx + e, cy + e)
            }
        };
        let rect = DirtyRect {
            x0: (x0.floor() as i32).clamp(0, w as i32),
            y0: (y0.floor() as i32).clamp(0, h as i32),
            x1: (x1.ceil() as i32 + 1).clamp(0, w as i32),
            y1: (y1.ceil() as i32 + 1).clamp(0, h as i32),
        };
        (!rect.is_empty()).then_some(rect)
    }

    #[inline]
    fn touches_tile(&self, tx0: i32, ty0: i32, tx1: i32, ty1: i32) -> bool {
        let circle_touches = |cx: f32, cy: f32, reach: f32| {
            let nx = cx.clamp(tx0 as f32, tx1 as f32);
            let ny = cy.clamp(ty0 as f32, ty1 as f32);
            let dx = cx - nx;
            let dy = cy - ny;
            dx * dx + dy * dy <= reach * reach
        };
        match *self {
            SolarPrim::OrbitSeg { ax, ay, bx, by, hw, .. } => {
                // Exact Liang-Barsky segment vs expanded tile AABB test (never clips diagonal corners).
                let pad = hw + 1.8;
                let min_x = tx0 as f32 - pad;
                let max_x = tx1 as f32 + pad;
                let min_y = ty0 as f32 - pad;
                let max_y = ty1 as f32 + pad;
                let dx = bx - ax;
                let dy = by - ay;
                let mut t0 = 0.0f32;
                let mut t1 = 1.0f32;
                let clip = |p: f32, q: f32, t0: &mut f32, t1: &mut f32| -> bool {
                    if p.abs() < 1e-8 {
                        q >= 0.0
                    } else {
                        let r = q / p;
                        if p < 0.0 {
                            if r > *t1 {
                                return false;
                            }
                            if r > *t0 {
                                *t0 = r;
                            }
                        } else {
                            if r < *t0 {
                                return false;
                            }
                            if r < *t1 {
                                *t1 = r;
                            }
                        }
                        true
                    }
                };
                clip(-dx, ax - min_x, &mut t0, &mut t1)
                    && clip(dx, max_x - ax, &mut t0, &mut t1)
                    && clip(-dy, ay - min_y, &mut t0, &mut t1)
                    && clip(dy, max_y - ay, &mut t0, &mut t1)
            }
            SolarPrim::SunCorona { cx, cy, r_px, .. } => {
                if !circle_touches(cx, cy, r_px * 2.65 + 2.0) {
                    return false;
                }
                // Skip tiles completely inside the opaque Sun disk (SunDisk overwrites 100% of them).
                let inner_r = (r_px - 2.0).max(0.0);
                if inner_r > 0.0 {
                    let fx = (tx0 as f32 - cx).abs().max((tx1 as f32 - cx).abs());
                    let fy = (ty0 as f32 - cy).abs().max((ty1 as f32 - cy).abs());
                    if fx * fx + fy * fy < inner_r * inner_r {
                        return false;
                    }
                }
                true
            }
            SolarPrim::SunDisk { cx, cy, r_px, .. } => circle_touches(cx, cy, r_px * 1.04 + 2.0),
            SolarPrim::Planet { cx, cy, r_px, ring, atmo_strength, .. } => {
                let mult = match ring {
                    Some(rg) => rg.outer + 0.08,
                    None if atmo_strength > 0.05 => 1.22,
                    None => 1.04,
                };
                circle_touches(cx, cy, r_px * mult + 2.0)
            }
            _ => true,
        }
    }

    /// For ringed planets, returns `false` on pure-ring tiles that never overlap the spinning globe
    /// or its atmospheric halo (so spin ticks skip ~70% of Saturn's ring tiles bit-exactly!).
    #[inline]
    fn touches_globe(&self, tx0: i32, ty0: i32, tx1: i32, ty1: i32) -> bool {
        match *self {
            SolarPrim::Planet { cx, cy, r_px, ring: Some(_), atmo_strength, .. } => {
                let mult = if atmo_strength > 0.05 { 1.25 } else { 1.06 };
                let reach = r_px * mult + 2.0;
                let nx = cx.clamp(tx0 as f32, tx1 as f32);
                let ny = cy.clamp(ty0 as f32, ty1 as f32);
                let dx = cx - nx;
                let dy = cy - ny;
                dx * dx + dy * dy <= reach * reach
            }
            _ => true,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(
        &self,
        chunk: &mut [u8],
        stride: usize,
        y_base: i32,
        tile: DirtyRect,
        theme: &SpaceTheme,
        textures: Option<&SolarTextures>,
        exp_lut: &[f32; EXP_LUT_N + 1],
    ) {
        match *self {
            SolarPrim::StarDot { cx, cy, r, core_col, halo_col, alpha, flare } => {
                let reach = (r * 1.9).max(flare) + 1.0;
                let reach2 = reach * reach;
                let inv_r2 = 2.6 / (r * r).max(0.04);
                let inv_r2_halo = inv_r2 * 0.45;
                let spike = (r * 0.24).max(0.28);
                let inv_flare = if flare > 0.0 { 1.0 / flare } else { 0.0 };
                let ya = tile.y0.max((cy - reach).floor() as i32);
                let yb = tile.y1.min((cy + reach).ceil() as i32 + 1);
                for y in ya..yb {
                    let dy = y as f32 + 0.5 - cy;
                    let dy2 = dy * dy;
                    if dy2 > reach2 {
                        continue;
                    }
                    let span = (reach2 - dy2).sqrt();
                    let xa = tile.x0.max((cx - span).floor() as i32);
                    let xb = tile.x1.min((cx + span).ceil() as i32 + 1);
                    let row_off = (y - y_base) as usize * stride;
                    let row = &mut chunk[row_off..row_off + stride];
                    let bayer_row = &BAYER4_F32[(y as usize) & 3];
                    for x in xa..xb {
                        let dx = x as f32 + 0.5 - cx;
                        let d2 = dx * dx + dy2;
                        let k_core = exp_neg_with(exp_lut, d2 * inv_r2);
                        let mut k_halo = exp_neg_with(exp_lut, d2 * inv_r2_halo) * 0.16;
                        if inv_flare > 0.0 {
                            let arm = |along: f32, across: f32| {
                                let k = (1.0 - along.abs() * inv_flare).max(0.0);
                                let q = across / (spike * (0.5 + 0.5 * k));
                                k * k * k * exp_neg_with(exp_lut, q * q)
                            };
                            k_halo += 0.55 * (arm(dx, dy) + arm(dy, dx));
                        }
                        let c_add = [
                            (core_col[0] * k_core + halo_col[0] * k_halo) * alpha,
                            (core_col[1] * k_core + halo_col[1] * k_halo) * alpha,
                            (core_col[2] * k_core + halo_col[2] * k_halo) * alpha,
                        ];
                        if c_add[0] + c_add[1] + c_add[2] > 1.2 {
                            let ux = x as usize;
                            store_px_row(row, ux, screen(load_px_row(row, ux), c_add), bayer_row);
                        }
                    }
                }
            }
            SolarPrim::OrbitSeg { ax, ay, bx, by, hw, c0, c1, a0, a1 } => {
                let (dx, dy) = (bx - ax, by - ay);
                let inv_len2 = 1.0 / (dx * dx + dy * dy).max(1e-6);
                let reach = hw + 1.5;
                let reach2 = reach * reach;
                let ya = tile.y0.max((ay.min(by) - reach).floor() as i32);
                let yb = tile.y1.min((ay.max(by) + reach).ceil() as i32 + 1);
                let xa_box = tile.x0.max((ax.min(bx) - reach).floor() as i32);
                let xb_box = tile.x1.min((ax.max(bx) + reach).ceil() as i32 + 1);
                let inv_dy = if dy.abs() > 1e-3 { 1.0 / dy } else { 0.0 };
                let pad_x = reach * (1.0 + (dx * inv_dy).abs()).min(8.0);
                let hw_plus = hw + 0.5;
                let da = a1 - a0;
                for y in ya..yb {
                    let py_w = y as f32 + 0.5;
                    let py = py_w - ay;
                    let (xa, xb) = if inv_dy != 0.0 {
                        let t0 = ((py_w - reach - ay) * inv_dy).clamp(0.0, 1.0);
                        let t1 = ((py_w + reach - ay) * inv_dy).clamp(0.0, 1.0);
                        let (x_a, x_b) = (ax + dx * t0, ax + dx * t1);
                        (
                            xa_box.max((x_a.min(x_b) - pad_x).floor() as i32),
                            xb_box.min((x_a.max(x_b) + pad_x).ceil() as i32 + 1),
                        )
                    } else {
                        (xa_box, xb_box)
                    };
                    if xa >= xb {
                        continue;
                    }
                    let row_off = (y - y_base) as usize * stride;
                    let row = &mut chunk[row_off..row_off + stride];
                    let bayer_row = &BAYER4_F32[(y as usize) & 3];
                    let py_dy = py * dy;
                    for x in xa..xb {
                        let px = x as f32 + 0.5 - ax;
                        let t_raw = (px * dx + py_dy) * inv_len2;
                        // Half-open [0, 1) prevents adjacent orbit segments from double-blending bright dots at vertices.
                        if t_raw >= 1.0 {
                            continue;
                        }
                        let t = t_raw.max(0.0);
                        let ex = px - dx * t;
                        let ey = py - dy * t;
                        let d2 = ex * ex + ey * ey;
                        if d2 >= reach2 {
                            continue;
                        }
                        let cov = (hw_plus - d2.sqrt()).clamp(0.0, 1.0);
                        let a = (a0 + da * t) * cov;
                        if a <= 0.002 {
                            continue;
                        }
                        let col = mix(c0, c1, t);
                        let ux = x as usize;
                        store_px_row(row, ux, screen(load_px_row(row, ux), palette::scale(col, a)), bayer_row);
                    }
                }
            }
            SolarPrim::Asteroid { cx, cy, r, lit_col, dark_col, lx, ly, seed } => {
                let reach = r * 1.28 + 1.0;
                let inv_r = 1.0 / r.max(0.6);
                let (sc, ss) = seed.sin_cos();
                let (s3, c3) = (seed * 1.7 + 0.9).sin_cos();
                let ya = tile.y0.max((cy - reach).floor() as i32);
                let yb = tile.y1.min((cy + reach).ceil() as i32 + 1);
                let xa = tile.x0.max((cx - reach).floor() as i32);
                let xb = tile.x1.min((cx + reach).ceil() as i32 + 1);
                let r_aa = r * 1.65;
                for y in ya..yb {
                    let dy = (y as f32 + 0.5 - cy) * inv_r;
                    let dy2 = dy * dy;
                    if dy2 > 1.55 {
                        continue;
                    }
                    let row_off = (y - y_base) as usize * stride;
                    let row = &mut chunk[row_off..row_off + stride];
                    let bayer_row = &BAYER4_F32[(y as usize) & 3];
                    for x in xa..xb {
                        let dx = (x as f32 + 0.5 - cx) * inv_r;
                        let d2 = dx * dx + dy2;
                        if d2 > 1.55 {
                            continue;
                        }
                        let d = d2.sqrt().max(1e-4);
                        let inv_d = 1.0 / d;
                        let ux = dx * inv_d;
                        let uy = dy * inv_d;
                        let c2 = ux * ux - uy * uy;
                        let s2 = 2.0 * ux * uy;
                        let c3u = c2 * ux - s2 * uy;
                        let s3u = s2 * ux + c2 * uy;
                        let c5 = c3u * c2 - s3u * s2;
                        let irr = 0.96
                            + 0.16 * (c2 * ss + s2 * sc)
                            + 0.11 * (c3u * c3 + s3u * s3)
                            + 0.06 * c5;
                        let cov = ((irr - d) * r_aa + 0.5).clamp(0.0, 1.0);
                        if cov <= 0.004 {
                            continue;
                        }
                        let r_norm = (d / irr).min(1.0);
                        let z = (1.0 - r_norm * r_norm).max(0.0).sqrt();
                        let facet = 0.18 * (c3u * sc - s3u * ss) + 0.12 * fast_sin(dx * 2.7 + dy * 1.9 + seed);
                        let nd = ((ux * lx + uy * ly) * 0.85 + z * 0.35 + facet).clamp(0.0, 1.0);
                        let rim = if nd > 0.72 { (nd - 0.72) * 1.4 } else { 0.0 };
                        let col = mix(dark_col, lit_col, (0.08 + 0.92 * nd + rim).clamp(0.0, 1.0));
                        let uxi = x as usize;
                        store_px_row(row, uxi, mix(load_px_row(row, uxi), col, cov), bayer_row);
                    }
                }
            }
            SolarPrim::SunCorona { cx, cy, r_px, corona_col, plasma_t } => {
                let reach = r_px * 2.65 + 1.5;
                let reach2 = reach * reach;
                let inv_r = 1.0 / r_px.max(1.0);
                let (st3, ct3) = (plasma_t * 0.32).sin_cos();
                let (st5, ct5) = (plasma_t * 0.48).sin_cos();
                let a_cos = 0.12 * ct3 - 0.08 * st5;
                let a_sin = 0.12 * st3 + 0.08 * ct5;

                let ya = tile.y0.max((cy - reach).floor() as i32);
                let yb = tile.y1.min((cy + reach).ceil() as i32 + 1);
                let xa_t = tile.x0.max((cx - reach).floor() as i32);
                let xb_t = tile.x1.min((cx + reach).ceil() as i32 + 1);
                if ya >= yb || xa_t >= xb_t {
                    return;
                }

                // Check minimum normalized d2 in this tile to choose 2x2 smooth outer-corona fast path.
                let nx = cx.clamp(xa_t as f32, xb_t as f32);
                let ny = cy.clamp(ya as f32, yb as f32);
                let min_dx = (nx - cx) * inv_r;
                let min_dy = (ny - cy) * inv_r;
                let min_d2 = min_dx * min_dx + min_dy * min_dy;

                let eval_outer_glow = |px: f32, py: f32| -> Rgb {
                    let dx = (px - cx) * inv_r;
                    let dy = (py - cy) * inv_r;
                    let dx2 = dx * dx;
                    let dy2 = dy * dy;
                    let d2 = dx2 + dy2;
                    if d2 >= 7.0225 {
                        return [0.0; 3];
                    }
                    let r2_out = (d2 - 0.96).max(0.0);
                    let inv_d2 = 1.0 / d2.max(1e-4);
                    let nx2 = dx2 * inv_d2;
                    let ny2 = dy2 * inv_d2;
                    let c4 = 1.0 - 8.0 * nx2 * ny2;
                    let s4 = 4.0 * dx * dy * (dx2 - dy2) * (inv_d2 * inv_d2);
                    let ray = 1.0 + c4 * a_cos + s4 * a_sin;
                    let outer_win = if d2 >= 1.06 { smoothstep(7.0, 1.5, d2) } else { 1.0 };
                    let inner_bloom = if d2 < 2.5 {
                        exp_neg_with(exp_lut, r2_out * 5.4 / ray) * 0.92
                    } else {
                        0.0
                    };
                    let outer_bloom =
                        exp_neg_with(exp_lut, r2_out * 1.45 / (0.88 + 0.12 * ray)) * 0.44 * outer_win;
                    [
                        corona_col[0] * (inner_bloom + outer_bloom * 0.90),
                        corona_col[1] * (inner_bloom * 0.86 + outer_bloom * 0.50),
                        corona_col[2] * (inner_bloom * 0.48 + outer_bloom * 0.18),
                    ]
                };

                if min_d2 >= 1.15 && (xb_t - xa_t) as usize <= TILE && (yb - ya) as usize <= TILE {
                    // Pure outer corona tile: smooth Gaussian glow -> evaluate on 2x2 coarse grid
                    // and bilinearly interpolate across each 2x2 cell (error < 0.05/255, ~3.5x faster!).
                    const MAX_G: usize = TILE / 2 + 1;
                    let w_span = (xb_t - xa_t) as usize;
                    let h_span = (yb - ya) as usize;
                    let gw = w_span.div_ceil(2) + 1;
                    let gh = h_span.div_ceil(2) + 1;
                    let mut grid = [[[0.0f32; 3]; MAX_G]; MAX_G];
                    for (gy, row) in grid.iter_mut().enumerate().take(gh) {
                        let py = (ya + (gy * 2) as i32) as f32 + 0.5;
                        for (gx, cell) in row.iter_mut().enumerate().take(gw) {
                            let px = (xa_t + (gx * 2) as i32) as f32 + 0.5;
                            *cell = eval_outer_glow(px, py);
                        }
                    }
                    let mut gy = 0usize;
                    let mut y = ya;
                    while y < yb {
                        let has_y1 = y + 1 < yb;
                        let row0_off = (y - y_base) as usize * stride;
                        let bayer0 = &BAYER4_F32[(y as usize) & 3];
                        let bayer1 = &BAYER4_F32[((y + 1) as usize) & 3];
                        let mut gx = 0usize;
                        let mut x = xa_t;
                        while x < xb_t {
                            let g00 = grid[gy][gx];
                            let g10 = grid[gy][gx + 1];
                            let g01 = grid[gy + 1][gx];
                            let g11 = grid[gy + 1][gx + 1];
                            let sum_max = (g00[0] + g00[1] + g00[2])
                                .max(g10[0] + g10[1] + g10[2])
                                .max(g01[0] + g01[1] + g01[2])
                                .max(g11[0] + g11[1] + g11[2]);
                            if sum_max > 0.6 {
                                let has_x1 = x + 1 < xb_t;
                                let ux0 = x as usize;
                                {
                                    let row0 = &mut chunk[row0_off..row0_off + stride];
                                    if g00[0] + g00[1] + g00[2] > 0.6 {
                                        store_px_row(row0, ux0, screen(load_px_row(row0, ux0), g00), bayer0);
                                    }
                                    if has_x1 {
                                        let g_r = [
                                            0.5 * (g00[0] + g10[0]),
                                            0.5 * (g00[1] + g10[1]),
                                            0.5 * (g00[2] + g10[2]),
                                        ];
                                        if g_r[0] + g_r[1] + g_r[2] > 0.6 {
                                            store_px_row(row0, ux0 + 1, screen(load_px_row(row0, ux0 + 1), g_r), bayer0);
                                        }
                                    }
                                }
                                if has_y1 {
                                    let row1_off = row0_off + stride;
                                    let row1 = &mut chunk[row1_off..row1_off + stride];
                                    let g_b = [
                                        0.5 * (g00[0] + g01[0]),
                                        0.5 * (g00[1] + g01[1]),
                                        0.5 * (g00[2] + g01[2]),
                                    ];
                                    if g_b[0] + g_b[1] + g_b[2] > 0.6 {
                                        store_px_row(row1, ux0, screen(load_px_row(row1, ux0), g_b), bayer1);
                                    }
                                    if has_x1 {
                                        let g_br = [
                                            0.25 * (g00[0] + g10[0] + g01[0] + g11[0]),
                                            0.25 * (g00[1] + g10[1] + g01[1] + g11[1]),
                                            0.25 * (g00[2] + g10[2] + g01[2] + g11[2]),
                                        ];
                                        if g_br[0] + g_br[1] + g_br[2] > 0.6 {
                                            store_px_row(
                                                row1,
                                                ux0 + 1,
                                                screen(load_px_row(row1, ux0 + 1), g_br),
                                                bayer1,
                                            );
                                        }
                                    }
                                }
                            }
                            gx += 1;
                            x += 2;
                        }
                        gy += 1;
                        y += 2;
                    }
                    return;
                }

                // Exact per-pixel path for Sun rim tiles intersecting d2 < 1.15.
                let inner_skip_r = (r_px - 1.5).max(0.0) * inv_r;
                let inner_skip_d2 = inner_skip_r * inner_skip_r;
                for y in ya..yb {
                    let dy_px = y as f32 + 0.5 - cy;
                    let dy2_px = dy_px * dy_px;
                    if dy2_px > reach2 {
                        continue;
                    }
                    let span = (reach2 - dy2_px).sqrt();
                    let xa = tile.x0.max((cx - span).floor() as i32);
                    let xb = tile.x1.min((cx + span).ceil() as i32 + 1);
                    let dy = dy_px * inv_r;
                    let dy2 = dy * dy;
                    let row_off = (y - y_base) as usize * stride;
                    let row = &mut chunk[row_off..row_off + stride];
                    let bayer_row = &BAYER4_F32[(y as usize) & 3];
                    for x in xa..xb {
                        let dx = (x as f32 + 0.5 - cx) * inv_r;
                        let dx2 = dx * dx;
                        let d2 = dx2 + dy2;
                        if d2 < inner_skip_d2 {
                            continue;
                        }
                        let r2_out = (d2 - 0.96).max(0.0);
                        let inv_d2 = 1.0 / d2.max(1e-4);
                        let nx2 = dx2 * inv_d2;
                        let ny2 = dy2 * inv_d2;
                        let c4 = 1.0 - 8.0 * nx2 * ny2;
                        let s4 = 4.0 * dx * dy * (dx2 - dy2) * (inv_d2 * inv_d2);
                        let ray = 1.0 + c4 * a_cos + s4 * a_sin;
                        let outer_win = if d2 >= 1.06 { smoothstep(7.0, 1.5, d2) } else { 1.0 };
                        let inner_bloom = if d2 < 2.5 {
                            exp_neg_with(exp_lut, r2_out * 5.4 / ray) * 0.92
                        } else {
                            0.0
                        };
                        let outer_bloom =
                            exp_neg_with(exp_lut, r2_out * 1.45 / (0.88 + 0.12 * ray)) * 0.44 * outer_win;
                        let glow_rgb = [
                            corona_col[0] * (inner_bloom + outer_bloom * 0.90),
                            corona_col[1] * (inner_bloom * 0.86 + outer_bloom * 0.50),
                            corona_col[2] * (inner_bloom * 0.48 + outer_bloom * 0.18),
                        ];
                        if glow_rgb[0] + glow_rgb[1] + glow_rgb[2] > 0.6 {
                            let ux = x as usize;
                            store_px_row(row, ux, screen(load_px_row(row, ux), glow_rgb), bayer_row);
                        }
                    }
                }
            }
            SolarPrim::SunDisk { cx, cy, r_px, u_cam, v_cam, n_cam, plasma_t } => {
                draw_sun_disk(chunk, stride, y_base, tile, cx, cy, r_px, u_cam, v_cam, n_cam, plasma_t, textures);
            }
            SolarPrim::Planet {
                kind,
                cx,
                cy,
                r_px,
                l_cam,
                half_cam,
                u_cam,
                v_cam,
                n_cam,
                cu_cam,
                cv_cam,
                atmo_col,
                atmo_strength,
                ring,
            } => {
                if ring.is_none() {
                    if let Some(tex) = textures {
                        if let Some((planet_tex, moon_tint)) = simple_planet_tex(kind, tex) {
                            draw_simple_textured_planet(
                                chunk,
                                stride,
                                y_base,
                                tile,
                                cx,
                                cy,
                                r_px,
                                l_cam,
                                u_cam,
                                v_cam,
                                n_cam,
                                atmo_col,
                                atmo_strength,
                                theme,
                                planet_tex,
                                moon_tint,
                                exp_lut,
                            );
                            return;
                        }
                    }
                }
                draw_general_planet(
                    chunk,
                    stride,
                    y_base,
                    tile,
                    kind,
                    cx,
                    cy,
                    r_px,
                    l_cam,
                    half_cam,
                    u_cam,
                    v_cam,
                    n_cam,
                    cu_cam,
                    cv_cam,
                    atmo_col,
                    atmo_strength,
                    ring,
                    theme,
                    textures,
                    exp_lut,
                );
            }
        }
    }
}

#[inline(always)]
fn simple_planet_tex(kind: PlanetKind, tex: &SolarTextures) -> Option<(&EquirectTex, Option<(Rgb, f32)>)> {
    match kind {
        PlanetKind::Mercury => Some((&tex.mercury, None)),
        PlanetKind::Venus => Some((&tex.venus, None)),
        PlanetKind::Mars => Some((&tex.mars, None)),
        PlanetKind::Jupiter => Some((&tex.jupiter, None)),
        PlanetKind::Neptune => Some((&tex.neptune, None)),
        PlanetKind::Pluto => Some((&tex.pluto, None)),
        PlanetKind::Moon(style) => {
            let tint = match style {
                MoonStyle::Luna => None,
                MoonStyle::Io => Some((hex(0xf2cb58), 0.72)),
                MoonStyle::Europa => Some((hex(0xf0ece2), 0.55)),
                MoonStyle::Ganymede => Some((hex(0xb6afa3), 0.42)),
                MoonStyle::Titan => Some((hex(0xe3a858), 0.75)),
                MoonStyle::Charon => Some((hex(0xb0b5bf), 0.35)),
            };
            Some((&tex.moon, tint))
        }
        PlanetKind::Earth | PlanetKind::Saturn | PlanetKind::Uranus => None,
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn draw_sun_disk(
    chunk: &mut [u8],
    stride: usize,
    y_base: i32,
    tile: DirtyRect,
    cx: f32,
    cy: f32,
    r_px: f32,
    u_cam: Vec3,
    v_cam: Vec3,
    n_cam: Vec3,
    plasma_t: f32,
    textures: Option<&SolarTextures>,
) {
    let reach = r_px * 1.04 + 1.5;
    let reach2 = reach * reach;
    let inv_r = 1.0 / r_px.max(1.0);
    let inner_opaque_r = (1.0 - 0.55 * inv_r).max(0.0);
    let inner_opaque_d2 = inner_opaque_r * inner_opaque_r;
    let pt14 = plasma_t * 1.4;
    let pt11 = plasma_t * 1.1;
    let ya = tile.y0.max(floor_i32(cy - reach));
    let yb = tile.y1.min(ceil_i32(cy + reach) + 1);
    if let Some(tex) = textures.map(|t| &t.sun) {
        for y in ya..yb {
            let dy_px = y as f32 + 0.5 - cy;
            let dy2_px = dy_px * dy_px;
            if dy2_px > reach2 {
                continue;
            }
            let span = (reach2 - dy2_px).sqrt();
            let xa = tile.x0.max(floor_i32(cx - span));
            let xb = tile.x1.min(ceil_i32(cx + span) + 1);
            let dy = dy_px * inv_r;
            let dy2 = dy * dy;
            let row_off = (y - y_base) as usize * stride;
            let row = &mut chunk[row_off..row_off + stride];
            let bayer_row = &BAYER4_F32[(y as usize) & 3];
            for x in xa..xb {
                let dx = (x as f32 + 0.5 - cx) * inv_r;
                let d2 = dx * dx + dy2;
                if d2 < inner_opaque_d2 {
                    let dz = (1.0 - d2).sqrt();
                    let sun_rgb = eval_sun_textured(dx, dy, dz, u_cam, v_cam, n_cam, pt14, pt11, tex);
                    store_px_row(row, x as usize, sun_rgb, bayer_row);
                    continue;
                }
                if d2 >= 1.06 {
                    continue;
                }
                let d = d2.sqrt();
                let cov = ((1.0 - d) * r_px + 0.5).clamp(0.0, 1.0);
                if cov <= 0.002 {
                    continue;
                }
                let dz = (1.0 - d2).max(0.0).sqrt();
                let sun_rgb = eval_sun_textured(dx, dy, dz, u_cam, v_cam, n_cam, pt14, pt11, tex);
                let ux = x as usize;
                let col = if cov >= 0.998 {
                    sun_rgb
                } else {
                    mix(load_px_row(row, ux), sun_rgb, cov)
                };
                store_px_row(row, ux, col, bayer_row);
            }
        }
    } else {
        for y in ya..yb {
            let dy_px = y as f32 + 0.5 - cy;
            let dy2_px = dy_px * dy_px;
            if dy2_px > reach2 {
                continue;
            }
            let span = (reach2 - dy2_px).sqrt();
            let xa = tile.x0.max(floor_i32(cx - span));
            let xb = tile.x1.min(ceil_i32(cx + span) + 1);
            let dy = dy_px * inv_r;
            let dy2 = dy * dy;
            let row_off = (y - y_base) as usize * stride;
            let row = &mut chunk[row_off..row_off + stride];
            let bayer_row = &BAYER4_F32[(y as usize) & 3];
            for x in xa..xb {
                let dx = (x as f32 + 0.5 - cx) * inv_r;
                let d2 = dx * dx + dy2;
                if d2 >= 1.06 {
                    continue;
                }
                let d = d2.sqrt();
                let cov = ((1.0 - d) * r_px + 0.5).clamp(0.0, 1.0);
                if cov <= 0.002 {
                    continue;
                }
                let dz = (1.0 - d2).max(0.0).sqrt();
                let bx = dx * u_cam[0] + dy * u_cam[1] + dz * u_cam[2];
                let by = dx * v_cam[0] + dy * v_cam[1] + dz * v_cam[2];
                let bz = dx * n_cam[0] + dy * n_cam[1] + dz * n_cam[2];
                let mu = dz.clamp(0.0, 1.0);
                let limb = mu.sqrt() * (0.86 + 0.14 * mu);
                let sun_rgb = eval_sun_procedural(bx, by, bz, limb, plasma_t);
                let ux = x as usize;
                let col = if cov >= 0.998 {
                    sun_rgb
                } else {
                    mix(load_px_row(row, ux), sun_rgb, cov)
                };
                store_px_row(row, ux, col, bayer_row);
            }
        }
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn draw_simple_textured_planet(
    chunk: &mut [u8],
    stride: usize,
    y_base: i32,
    tile: DirtyRect,
    cx: f32,
    cy: f32,
    r_px: f32,
    l_cam: Vec3,
    u_cam: Vec3,
    v_cam: Vec3,
    n_cam: Vec3,
    atmo_col: Rgb,
    atmo_strength: f32,
    theme: &SpaceTheme,
    tex: &EquirectTex,
    moon_tint: Option<(Rgb, f32)>,
    exp_lut: &[f32; EXP_LUT_N + 1],
) {
    let has_atmo_cfg = atmo_strength > 0.05;
    let reach_mult = if has_atmo_cfg { 1.22 } else { 1.04 };
    let reach_mult2 = reach_mult * reach_mult;
    let reach = r_px * reach_mult + 1.5;
    let reach2 = reach * reach;
    let inv_r = 1.0 / r_px.max(0.5);
    let inner_opaque_r = (1.0 - 0.55 * inv_r).max(0.0);
    let inner_opaque_d2 = (inner_opaque_r * inner_opaque_r).min(0.96);

    let wrap = if has_atmo_cfg { 0.11 } else { 0.04 };
    let inv_wrap = 1.0 / (1.0 + wrap);
    let ambient_floor = if has_atmo_cfg { 0.165 } else { 0.145 };
    let amb_col = if theme.ambient_mix > 0.0 {
        mix(hex(0x162140), theme.ambient_tint, theme.ambient_mix)
    } else {
        hex(0x162140)
    };
    let amb_rgb = [
        ambient_floor * (0.45 + 0.55 * amb_col[0] * (1.0 / 64.0)),
        ambient_floor * (0.45 + 0.55 * amb_col[1] * (1.0 / 64.0)),
        ambient_floor * (0.45 + 0.55 * amb_col[2] * (1.0 / 64.0)),
    ];
    let tw_col = mix(atmo_col, hex(0xff8e4a), 0.35);

    let ya = tile.y0.max(floor_i32(cy - reach));
    let yb = tile.y1.min(ceil_i32(cy + reach) + 1);
    for y in ya..yb {
        let dy_px = y as f32 + 0.5 - cy;
        let dy2 = dy_px * dy_px;
        if dy2 > reach2 {
            continue;
        }
        let span = (reach2 - dy2).sqrt();
        let xa = tile.x0.max(floor_i32(cx - span));
        let xb = tile.x1.min(ceil_i32(cx + span) + 1);
        let py = dy_px * inv_r;
        let py2 = py * py;
        let row_off = (y - y_base) as usize * stride;
        let row = &mut chunk[row_off..row_off + stride];
        let bayer_row = &BAYER4_F32[(y as usize) & 3];
        let py_u = py * u_cam[1];
        let py_v = py * v_cam[1];
        let py_n = py * n_cam[1];
        let py_l = py * l_cam[1];
        for x in xa..xb {
            let px = (x as f32 + 0.5 - cx) * inv_r;
            let d2 = px * px + py2;
            if d2 < inner_opaque_d2 {
                // Fast opaque interior: zero d2.sqrt, zero bg load, zero mix, zero halo!
                let dz = (1.0 - d2).sqrt();
                let bx = px * u_cam[0] + py_u + dz * u_cam[2];
                let by = px * v_cam[0] + py_v + dz * v_cam[2];
                let bz = px * n_cam[0] + py_n + dz * n_cam[2];
                let mut albedo = tex.sample_dir_rgb(bx, by, bz);
                if let Some((tc, amt)) = moon_tint {
                    albedo = mix(albedo, tc, amt);
                }
                let ndotl = px * l_cam[0] + py_l + dz * l_cam[2];
                let col = apply_planet_lighting(
                    albedo,
                    ndotl,
                    dz,
                    atmo_col,
                    tw_col,
                    atmo_strength,
                    1.0,
                    amb_rgb,
                    wrap,
                    inv_wrap,
                    [0.0; 3],
                    0.0,
                );
                store_px_row(row, x as usize, col, bayer_row);
                continue;
            }
            if d2 > reach_mult2 {
                continue;
            }
            let (d, cov) = if d2 < 1.08 {
                let d = d2.sqrt();
                (d, ((1.0 - d) * r_px + 0.5).clamp(0.0, 1.0))
            } else {
                (0.0, 0.0)
            };
            let has_atmo = has_atmo_cfg && d2 <= 1.54;
            if cov <= 0.002 && !has_atmo {
                continue;
            }
            let ux = x as usize;
            let mut col = if cov < 0.998 { load_px_row(row, ux) } else { [0.0; 3] };
            if cov > 0.002 {
                let dz = (1.0 - d2).max(0.0).sqrt();
                let bx = px * u_cam[0] + py_u + dz * u_cam[2];
                let by = px * v_cam[0] + py_v + dz * v_cam[2];
                let bz = px * n_cam[0] + py_n + dz * n_cam[2];
                let mut albedo = tex.sample_dir_rgb(bx, by, bz);
                if let Some((tc, amt)) = moon_tint {
                    albedo = mix(albedo, tc, amt);
                }
                let ndotl = px * l_cam[0] + py_l + dz * l_cam[2];
                let p_rgb = apply_planet_lighting(
                    albedo,
                    ndotl,
                    dz,
                    atmo_col,
                    tw_col,
                    atmo_strength,
                    1.0,
                    amb_rgb,
                    wrap,
                    inv_wrap,
                    [0.0; 3],
                    0.0,
                );
                col = mix(col, p_rgb, cov);
            }
            if has_atmo && d2 > 0.96 {
                let d_halo = if d > 0.0 { d } else { d2.sqrt() };
                let inv_d = 1.0 / d_halo.max(1e-4);
                let nd_limb = (px * l_cam[0] + py_l) * inv_d;
                let sun_side = smoothstep(-0.25, 0.55, nd_limb);
                let fall = exp_neg_with(exp_lut, (d_halo - 1.0).max(0.0) * 16.0);
                let halo_a = fall * sun_side * atmo_strength * 0.44;
                if halo_a > 0.003 {
                    col = screen(col, palette::scale(atmo_col, halo_a));
                }
            }
            store_px_row(row, ux, col, bayer_row);
        }
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn draw_general_planet(
    chunk: &mut [u8],
    stride: usize,
    y_base: i32,
    tile: DirtyRect,
    kind: PlanetKind,
    cx: f32,
    cy: f32,
    r_px: f32,
    l_cam: Vec3,
    half_cam: Vec3,
    u_cam: Vec3,
    v_cam: Vec3,
    n_cam: Vec3,
    cu_cam: Vec3,
    cv_cam: Vec3,
    atmo_col: Rgb,
    atmo_strength: f32,
    ring: Option<RingSpec>,
    theme: &SpaceTheme,
    textures: Option<&SolarTextures>,
    exp_lut: &[f32; EXP_LUT_N + 1],
) {
    let reach_mult = match ring {
        Some(rg) => rg.outer + 0.08,
        None if atmo_strength > 0.05 => 1.22,
        None => 1.04,
    };
    let reach_mult2 = reach_mult * reach_mult;
    let reach = r_px * reach_mult + 1.5;
    let reach2 = reach * reach;
    let inv_r = 1.0 / r_px.max(0.5);
    let inner_opaque_r = (1.0 - 0.55 * inv_r).max(0.0);
    let inner_opaque_d2 = (inner_opaque_r * inner_opaque_r).min(0.96);
    let ya = tile.y0.max(floor_i32(cy - reach));
    let yb = tile.y1.min(ceil_i32(cy + reach) + 1);
    let ring_nz_ok = ring.is_some() && n_cam[2].abs() > 0.035;
    let ring_edge_w = if ring.is_some() {
        1.0 - smoothstep(0.035, 0.14, n_cam[2].abs())
    } else {
        0.0
    };
    let n_xy = (n_cam[0] * n_cam[0] + n_cam[1] * n_cam[1]).sqrt().max(1e-4);
    let inv_n_xy = 1.0 / n_xy;
    let l_dot_n = dot3(l_cam, n_cam);
    let inv_nz = if ring_nz_ok { 1.0 / n_cam[2] } else { 0.0 };
    let nx_over_nz = n_cam[0] * inv_nz;
    let ny_over_nz = n_cam[1] * inv_nz;
    let ring_lit_base = 0.58 + 0.42 * l_dot_n.abs();
    let saturn_shadow_ok = ring.is_some_and(|rg| rg.is_saturn) && l_dot_n.abs() > 0.04;
    let inv_neg_l_dot_n = if saturn_shadow_ok { -1.0 / l_dot_n } else { 0.0 };
    let sh_fade = if saturn_shadow_ok { smoothstep(0.04, 0.14, l_dot_n.abs()) } else { 0.0 };
    let saturn_strip = textures.map(|t| t.saturn_ring.as_slice());

    let wrap = if atmo_strength > 0.05 { 0.11 } else { 0.04 };
    let inv_wrap = 1.0 / (1.0 + wrap);
    let ambient_floor = if atmo_strength > 0.05 { 0.165 } else { 0.145 };
    let amb_col = if theme.ambient_mix > 0.0 {
        mix(hex(0x162140), theme.ambient_tint, theme.ambient_mix)
    } else {
        hex(0x162140)
    };
    let amb_rgb = [
        ambient_floor * (0.45 + 0.55 * amb_col[0] * (1.0 / 64.0)),
        ambient_floor * (0.45 + 0.55 * amb_col[1] * (1.0 / 64.0)),
        ambient_floor * (0.45 + 0.55 * amb_col[2] * (1.0 / 64.0)),
    ];
    let tw_col = mix(atmo_col, hex(0xff8e4a), 0.35);
    let rg_min2 = ring.map_or(0.0, |rg| (rg.inner - 0.06).max(0.0).powi(2));
    let rg_max2 = ring.map_or(0.0, |rg| (rg.outer + 0.06).powi(2));

    for y in ya..yb {
        let dy_px = y as f32 + 0.5 - cy;
        let dy2 = dy_px * dy_px;
        if dy2 > reach2 {
            continue;
        }
        let span = (reach2 - dy2).sqrt();
        let xa = tile.x0.max(floor_i32(cx - span));
        let xb = tile.x1.min(ceil_i32(cx + span) + 1);
        let py = dy_px * inv_r;
        let py2 = py * py;
        let row_off = (y - y_base) as usize * stride;
        let row = &mut chunk[row_off..row_off + stride];
        let bayer_row = &BAYER4_F32[(y as usize) & 3];
        for x in xa..xb {
            let px = (x as f32 + 0.5 - cx) * inv_r;
            let d2 = px * px + py2;
            if d2 > reach_mult2 {
                continue;
            }
            let (d, cov) = if d2 < inner_opaque_d2 {
                (0.0, 1.0)
            } else if d2 < 1.08 {
                let d = d2.sqrt();
                (d, ((1.0 - d) * r_px + 0.5).clamp(0.0, 1.0))
            } else {
                (0.0, 0.0)
            };

            let mut z_ring = 0.0f32;
            let mut ring_rgb = [0.0f32; 3];
            let mut ring_alpha = 0.0f32;
            if let Some(rg) = ring {
                if ring_nz_ok {
                    z_ring = -(px * n_cam[0] + py * n_cam[1]) * inv_nz;
                    // Back half of ring (z_ring < 0) is 100% occluded inside the opaque planet disk!
                    if !(cov >= 0.998 && z_ring < 0.0) {
                        let r_ring2 = d2 + z_ring * z_ring;
                        if r_ring2 >= rg_min2 && r_ring2 <= rg_max2 {
                            let r_ring = r_ring2.sqrt();
                            let px_w = if rg.is_saturn && r_ring > 1.32 && r_ring < 2.20 {
                                inv_r
                            } else {
                                let inv_rr = 1.0 / r_ring.max(1e-4);
                                let dr_dx = (px - z_ring * nx_over_nz) * inv_rr;
                                let dr_dy = (py - z_ring * ny_over_nz) * inv_rr;
                                ((dr_dx * dr_dx + dr_dy * dr_dy).sqrt() * inv_r)
                                    .max(inv_r)
                                    .min(inv_r.max(0.22))
                            };
                            let (rc, ra) = saturn_ring_sample(r_ring, px_w, rg.is_saturn, saturn_strip);
                            if ra > 0.002 {
                                let proj = px * l_cam[0] + py * l_cam[1] + z_ring * l_cam[2];
                                let shadow = if proj < 0.0 {
                                    let perp = (r_ring2 - proj * proj).max(0.0).sqrt();
                                    0.24 + 0.76 * smoothstep(0.92, 1.06, perp)
                                } else {
                                    1.0
                                };
                                let ring_lit = ring_lit_base * shadow;
                                ring_rgb = palette::scale(rc, ring_lit);
                                ring_alpha = ra;
                            }
                        }
                    }
                }
                if ring_edge_w > 0.004 {
                    let perp_px = (px * n_cam[0] + py * n_cam[1]).abs() * inv_n_xy * r_px;
                    let along = (-px * n_cam[1] + py * n_cam[0]) * inv_n_xy;
                    let abs_along = along.abs();
                    if perp_px <= 2.3 && abs_along <= rg.outer + 0.04 {
                        let thick = if rg.is_saturn { 1.65 } else { 1.15 };
                        let radial_fade = 1.0 - smoothstep(rg.outer - 0.08, rg.outer + 0.03, abs_along);
                        let needle = (1.0 - smoothstep(0.45, thick, perp_px)) * radial_fade * ring_edge_w;
                        let edge_a = needle * if rg.is_saturn { 0.84 } else { 0.36 };
                        if edge_a > ring_alpha {
                            let base_rc = if rg.is_saturn { hex(0xe4d6bc) } else { hex(0xa8eaf5) };
                            let edge_lit = 0.62 + 0.38 * l_dot_n.abs();
                            ring_rgb = palette::scale(base_rc, edge_lit);
                            ring_alpha = edge_a;
                            z_ring = 0.05;
                        }
                    }
                }
            }

            let has_atmo = atmo_strength > 0.05 && (0.81..=1.54).contains(&d2);
            if cov <= 0.002 && ring_alpha <= 0.002 && !has_atmo {
                continue;
            }

            let ux = x as usize;
            let need_bg = cov < 0.998 || (ring_alpha > 0.002 && z_ring < 0.0);
            let mut col = if need_bg { load_px_row(row, ux) } else { [0.0; 3] };

            // 1. Back half of ring (behind planet)
            if ring_alpha > 0.002 && z_ring < 0.0 {
                col = mix(col, ring_rgb, ring_alpha);
            }

            // 2. Planet sphere
            if cov > 0.002 {
                let dz = (1.0 - d2).max(0.0).sqrt();
                let mut ring_shadow = 1.0f32;
                if saturn_shadow_ok {
                    let n_dot_p = px * n_cam[0] + py * n_cam[1] + dz * n_cam[2];
                    let t_hit = n_dot_p * inv_neg_l_dot_n;
                    if t_hit > 0.0 {
                        let hx = px + t_hit * l_cam[0];
                        let hy = py + t_hit * l_cam[1];
                        let hz = dz + t_hit * l_cam[2];
                        let rh2 = hx * hx + hy * hy + hz * hz;
                        if (1.22 * 1.22..=2.30 * 2.30).contains(&rh2) {
                            ring_shadow = 1.0 - saturn_ring_shadow_opacity(rh2.sqrt()) * sh_fade;
                        }
                    }
                }
                let p_rgb = shade_planet_pixel(
                    kind,
                    px,
                    py,
                    dz,
                    l_cam,
                    half_cam,
                    u_cam,
                    v_cam,
                    n_cam,
                    cu_cam,
                    cv_cam,
                    atmo_col,
                    tw_col,
                    atmo_strength,
                    ring_shadow,
                    amb_rgb,
                    wrap,
                    inv_wrap,
                    textures,
                );
                col = if cov >= 0.998 { p_rgb } else { mix(col, p_rgb, cov) };
            }

            // 3. Soft sunlit outer atmospheric halo outside the planet limb
            if atmo_strength > 0.05 && d2 > 0.96 && d2 <= 1.54 {
                let d_halo = if d > 0.0 { d } else { d2.sqrt() };
                let inv_d = 1.0 / d_halo.max(1e-4);
                let nd_limb = (px * l_cam[0] + py * l_cam[1]) * inv_d;
                let sun_side = smoothstep(-0.25, 0.55, nd_limb);
                let fall = exp_neg_with(exp_lut, (d_halo - 1.0).max(0.0) * 16.0);
                let halo_a = fall * sun_side * atmo_strength * 0.44;
                if halo_a > 0.003 {
                    col = screen(col, palette::scale(atmo_col, halo_a));
                }
            }

            // 4. Front half of ring (passing cleanly in front of planet)
            if ring_alpha > 0.002 && z_ring >= 0.0 {
                col = mix(col, ring_rgb, ring_alpha);
            }

            store_px_row(row, ux, col, bayer_row);
        }
    }
}

// ---------------------------------------------------------------------------
// SolarSystemEngine: Cached Backdrop + Baked Orbits + Parallel 32x32 Tile Renderer
// ---------------------------------------------------------------------------

type CamSig = (u32, u32, bool, u32, u32);

struct DynPrim {
    prim: SolarPrim,
    /// Deterministic signature of this primitive's full visual state.
    sig: u64,
    /// For ringed planets, spin-invariant signature used on pure-ring tiles.
    ring_only_sig: u64,
}

pub struct SolarSystemEngine {
    key: Option<BackdropKey>,
    backdrop: Vec<u8>,
    backdrop_orbits: Vec<u8>,
    orbit_cache_key: Option<(BackdropKey, CamSig)>,
    cached_front_orbits: Vec<SolarPrim>,
    front_orbit_offsets: Vec<u32>,
    front_orbit_ids: Vec<u16>,
    tiles_x: usize,
    tiles_y: usize,
    has_prev_frame: bool,
    prev_tile_sig: Vec<(u64, u64)>,
    cur_tile_sig: Vec<(u64, u64)>,
    prev_dyn_dirty: Vec<u8>,
    cur_dyn_dirty: Vec<u8>,
    prev_orbit_dirty: Vec<u8>,
    cur_orbit_dirty: Vec<u8>,
    prev_cam_sig: Option<CamSig>,
    prev_hue_step: Option<i32>,
    heads: Vec<i32>,
    nodes: Vec<(u32, i32)>,
    color: LiveColor,
    accent: [u8; 3],
    pointer: PointerState,
    user_yaw_rad: f32,
    user_pitch_rad: f32,
    show_orbits: bool,
    show_asteroids: bool,
}

impl Default for SolarSystemEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl SolarSystemEngine {
    pub fn new() -> Self {
        Self {
            key: None,
            backdrop: Vec::new(),
            backdrop_orbits: Vec::new(),
            orbit_cache_key: None,
            cached_front_orbits: Vec::new(),
            front_orbit_offsets: Vec::new(),
            front_orbit_ids: Vec::new(),
            tiles_x: 0,
            tiles_y: 0,
            has_prev_frame: false,
            prev_tile_sig: Vec::new(),
            cur_tile_sig: Vec::new(),
            prev_dyn_dirty: Vec::new(),
            cur_dyn_dirty: Vec::new(),
            prev_orbit_dirty: Vec::new(),
            cur_orbit_dirty: Vec::new(),
            prev_cam_sig: None,
            prev_hue_step: None,
            heads: Vec::new(),
            nodes: Vec::new(),
            color: LiveColor::Default,
            accent: [0, 120, 215],
            pointer: PointerState::default(),
            user_yaw_rad: 0.0,
            user_pitch_rad: 0.0,
            show_orbits: true,
            show_asteroids: true,
        }
    }

    pub fn set_show_orbits(&mut self, show: bool) {
        if self.show_orbits != show {
            self.show_orbits = show;
            self.orbit_cache_key = None;
            self.has_prev_frame = false;
        }
    }

    pub fn set_show_asteroids(&mut self, show: bool) {
        if self.show_asteroids != show {
            self.show_asteroids = show;
            self.has_prev_frame = false;
        }
    }

    pub fn adjust_orbit(&mut self, dyaw: f32, dpitch: f32) {
        if dyaw.is_finite() {
            let mut next_yaw = (self.user_yaw_rad + dyaw) % TAU;
            if next_yaw > std::f32::consts::PI {
                next_yaw -= TAU;
            } else if next_yaw < -std::f32::consts::PI {
                next_yaw += TAU;
            }
            self.user_yaw_rad = next_yaw;
        }
        if dpitch.is_finite() {
            let min_dp = (MIN_PITCH_DEG - BASE_PITCH_DEG).to_radians();
            let max_dp = (MAX_PITCH_DEG - BASE_PITCH_DEG).to_radians();
            self.user_pitch_rad = (self.user_pitch_rad + dpitch).clamp(min_dp, max_dp);
        }
    }

    pub fn reset_orbit(&mut self) {
        self.user_yaw_rad = 0.0;
        self.user_pitch_rad = 0.0;
    }

    #[allow(dead_code)]
    pub fn user_orbit(&self) -> (f32, f32) {
        (self.user_yaw_rad, self.user_pitch_rad)
    }

    pub fn set_color(&mut self, color: LiveColor, accent: [u8; 3]) {
        self.color = color;
        self.accent = accent;
    }

    pub fn set_pointer(&mut self, x: f32, y: f32, active: bool) {
        let _ = (x, y, active);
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

    fn ensure_backdrop(&mut self, key: BackdropKey) -> bool {
        if self.key == Some(key) && self.backdrop.len() == (key.w * key.h * 4) as usize {
            return false;
        }
        self.key = Some(key);
        self.orbit_cache_key = None;
        let (iw, ih) = (key.w as usize, key.h as usize);
        let stride = iw * 4;
        self.backdrop.resize(stride * ih, 255);
        self.backdrop_orbits.resize(stride * ih, 255);
        self.tiles_x = iw.div_ceil(TILE);
        self.tiles_y = ih.div_ceil(TILE);
        let n_tiles = self.tiles_x * self.tiles_y;
        self.has_prev_frame = false;
        self.prev_tile_sig.clear();
        self.prev_tile_sig.resize(n_tiles, (0, 0));
        self.cur_tile_sig.resize(n_tiles, (0, 0));
        self.prev_dyn_dirty.clear();
        self.prev_dyn_dirty.resize(n_tiles, 0);
        self.cur_dyn_dirty.resize(n_tiles, 0);
        self.prev_orbit_dirty.clear();
        self.prev_orbit_dirty.resize(n_tiles, 0);
        self.cur_orbit_dirty.resize(n_tiles, 0);
        self.prev_cam_sig = None;
        self.heads.resize(n_tiles, -1);

        let theme = SpaceTheme::for_backdrop(key.color, key.accent, key.hue_step);
        let (wf, hf) = (key.w as f32, key.h as f32);
        let ar = (wf / hf.max(1.0)).max(0.5);
        let exp_lut = exp_neg_lut();

        // Native-4K high-contrast Milky Way palette harmonized with active Live Color theme.
        let hue_m = step_hue(key.color, key.hue_step);
        let mw_arm_col = if theme.ambient_mix > 0.0 && hue_m.is_none() {
            mix(theme.mw_dust, hex(0x1b3364), 0.40)
        } else {
            hue_rot(hex(0x1a3160), &hue_m)
        };
        let mw_cloud_col = if theme.ambient_mix > 0.0 && hue_m.is_none() {
            mix(palette::scale(theme.mw_dust, 1.55), hex(0x6e90c4), 0.42)
        } else {
            hue_rot(hex(0x6c8ec4), &hue_m)
        };
        let mw_bulge_col = if theme.ambient_mix > 0.0 && hue_m.is_none() {
            mix(palette::scale(theme.mw_core, 1.85), hex(0xd48e4a), 0.48)
        } else {
            hue_rot(hex(0xd6924e), &hue_m)
        };
        let mw_hii_rose = if theme.ambient_mix > 0.0 && hue_m.is_none() {
            mix(theme.mw_core, hex(0xa83a64), 0.55)
        } else {
            hue_rot(hex(0xa83a64), &hue_m)
        };
        let mw_hii_cyan = if theme.ambient_mix > 0.0 && hue_m.is_none() {
            mix(theme.mw_dust, hex(0x3a88ae), 0.55)
        } else {
            hue_rot(hex(0x3a88ae), &hue_m)
        };
        let mw_dust_amber = if theme.ambient_mix > 0.0 && hue_m.is_none() {
            mix(theme.mw_core, hex(0x3a2114), 0.50)
        } else {
            hue_rot(hex(0x3a2114), &hue_m)
        };

        // Anatomically clustered starfield: ~65% tightly concentrated along the Milky Way plane
        // (and dimmed realistically by the Great Rift dark dust lanes!), ~35% deep-sky field stars.
        let res_scale = (f64::from(key.w) * f64::from(key.h) / (1920.0 * 1080.0)).max(0.25).sqrt();
        let n_field = (res_scale * 820.0).round() as u32;
        let n_mw_stars = (res_scale * 3400.0).round() as u32;
        let star_spectral = [
            theme.star_tints[1], // hot O/B blue-white
            theme.star_tints[0], // crisp white
            theme.star_tints[2], // warm G/K gold
            theme.star_tints[3], // M amber-orange
        ];

        // (sx, sy, radius_px, lum, col, flare_len)
        struct BgStar {
            sx: f32,
            sy: f32,
            inv_r2: f32,
            reach: f32,
            lum: f32,
            col: Rgb,
            flare: f32,
        }
        let mut bg_stars: Vec<BgStar> = Vec::with_capacity((n_field + n_mw_stars) as usize);
        let ks_bg = (hf / 1080.0).max(0.5);

        // 1. Deep-sky field stars across the whole celestial sphere (crisp optical pinpoints).
        for i in 0..n_field {
            let sx = 1.5 + rnd(i, 10) * (wf - 3.0);
            let sy = 1.5 + rnd(i, 11) * (hf - 3.0);
            let mag_r = rnd(i, 12);
            let bright = mag_r.powf(3.6);
            let lum = 0.14 + 0.86 * bright;
            let rad = (0.42 + 0.54 * bright) * ks_bg.sqrt();
            let reach = (rad * 1.9).clamp(1.2, 3.0);
            let flare = if bright > 0.78 && i % 4 == 0 { (3.6 * ks_bg).min(7.5) } else { 0.0 };
            let scol = star_spectral[(hash32(i ^ 0x1357) % 4) as usize];
            bg_stars.push(BgStar {
                sx,
                sy,
                inv_r2: 3.2 / (rad * rad).max(0.18),
                reach: reach.max(flare),
                lum,
                col: scol,
                flare,
            });
        }

        // 2. Dense Milky Way galactic plane star clouds (Gaussian concentration around u = 0,
        //    clustered along Sagittarius/Scutum/Cygnus and attenuated by Great Rift dark dust!).
        const COS_A: f32 = 0.857;
        const SIN_A: f32 = 0.515;
        for i in 0..n_mw_stars {
            let id = i.wrapping_add(50_000);
            // Approximate Gaussian around u = 0 by summing 3 centered uniform samples (Irwin-Hall).
            let g_u = (rnd(id, 20) + rnd(id, 21) + rnd(id, 22) - 1.5) * 0.155;
            // Slightly denser toward the Sagittarius galactic core (v ~ -0.35).
            let raw_v = (rnd(id, 23) * 2.0 - 1.0) * (0.56 * ar + 0.30);
            let v = if i % 4 == 0 {
                -0.36 + (rnd(id, 24) + rnd(id, 25) - 1.0) * 0.48
            } else {
                raw_v
            };
            let px = v * COS_A + g_u * SIN_A;
            let py = -v * SIN_A + g_u * COS_A;
            let xn = px / ar + 0.50;
            let yf = py + 0.50;
            if !(0.002..=0.998).contains(&xn) || !(0.002..=0.998).contains(&yf) {
                continue;
            }
            let (u_act, v_act, clear) = milky_way_coords_and_dust(xn, yf, ar, exp_lut);
            // Keep stars looking realistically carved by the Great Rift dark dust!
            if clear < 0.28 && rnd(id, 26) > clear * 1.4 {
                continue;
            }
            let mag = rnd(id, 27).powf(3.8);
            let band_boost = 0.45 + 0.55 * exp_neg_with(exp_lut, u_act * u_act * 28.0);
            let lum = (0.11 + 0.72 * mag) * band_boost * (0.25 + 0.75 * clear);
            if lum < 0.08 {
                continue;
            }
            let rad = (0.36 + 0.44 * mag) * ks_bg.sqrt();
            let reach = (rad * 1.85).clamp(1.1, 2.6);
            // Core stars lean warm gold/white; outer arm stars lean hot blue-white!
            let core_near = exp_neg_with(exp_lut, (v_act + 0.36).powi(2) * 3.8);
            let pick = hash32(id ^ 0x9e37) % 10;
            let scol = if core_near > 0.45 && pick < 6 {
                mix(star_spectral[2], star_spectral[3], rnd(id, 28) * 0.45)
            } else if pick < 5 {
                star_spectral[0]
            } else if pick < 8 {
                star_spectral[1]
            } else {
                star_spectral[2]
            };
            bg_stars.push(BgStar {
                sx: xn * wf,
                sy: yf * hf,
                inv_r2: 3.4 / (rad * rad).max(0.16),
                reach,
                lum,
                col: scol,
                flare: 0.0,
            });
        }

        // Row-bucket stars into 8-px horizontal strips so ensure_backdrop stays fast (<40ms @ 4K).
        const STAR_STRIP: usize = 8;
        let n_strips = ih.div_ceil(STAR_STRIP);
        let mut strip_stars: Vec<Vec<u32>> = vec![Vec::new(); n_strips];
        for (si, st) in bg_stars.iter().enumerate() {
            let ya = ((st.sy - st.reach).floor().max(0.0) as usize) / STAR_STRIP;
            let yb = (((st.sy + st.reach).ceil().max(0.0) as usize) / STAR_STRIP).min(n_strips.saturating_sub(1));
            for bucket in strip_stars.iter_mut().take(yb + 1).skip(ya) {
                bucket.push(si as u32);
            }
        }

        let pool = live_pool();
        let parts = if ih < 128 { 1 } else { (pool.workers() * 2).min(ih) };
        let per = ih.div_ceil(parts);
        let spans: Vec<(usize, usize)> =
            (0..parts).map(|i| (i * per, ((i + 1) * per).min(ih))).filter(|s| s.0 < s.1).collect();
        let jobs = split_rows(&mut self.backdrop, stride, &spans);
        let job = |i: usize| {
            let mut g = lock(&jobs[i]);
            let (y0, _, ref mut chunk) = *g;
            let mut acc = vec![[0f32; 3]; iw];
            for (dy, out) in chunk.chunks_exact_mut(stride).enumerate() {
                let y = y0 + dy;
                let py = y as f32 + 0.5;
                let yf = py / hf;
                for (x, dst) in acc.iter_mut().enumerate() {
                    let xn = (x as f32 + 0.5) / wf;
                    let r_d2 = ((xn - 0.50) * 1.15).powi(2) + ((yf - 0.50) * 1.05).powi(2);
                    // Deep obsidian space base so the Milky Way, stars, and planets have crisp contrast.
                    let base_mid = palette::scale(theme.sky_mid, 0.58);
                    let base_edge = palette::scale(theme.sky_edge, 0.65);
                    let mut c = mix(base_mid, base_edge, smoothstep(0.04, 0.84, r_d2));

                    // High-contrast native-4K Milky Way galactic band + deep Great Rift dark dust lanes.
                    let (u, v, clear) = milky_way_coords_and_dust(xn, yf, ar, exp_lut);
                    let u2 = u * u;
                    if u2 < 0.30 {
                        let halo_env = exp_neg_with(exp_lut, u2 * 16.0);
                        let arm_env = exp_neg_with(exp_lut, u2 * 38.0);
                        let core_band = exp_neg_with(exp_lut, u2 * 92.0);

                        // Domain-warped 5-octave billowy star clouds with tight high-contrast filament curve.
                        let wx = mw_noise2(v * 2.6 + 1.3, u * 4.4 - 2.1) * 0.48;
                        let wy = mw_noise2(v * 2.6 - 5.1, u * 4.4 + 3.7) * 0.48;
                        let cloud_n = mw_fbm5(v * 3.2 + wx, u * 5.8 + wy);
                        let fine_n = mw_fbm5(v * 9.5 - wy * 1.4, u * 15.5 + wx * 1.4);
                        let c_curve = smoothstep(0.34, 0.88, cloud_n);
                        let clumpy = c_curve * c_curve * (0.42 + 0.72 * fine_n);

                        // Tighter, dramatic warm golden Sagittarius bulge (lower-left along band).
                        let bulge_d2 = ((v + 0.36) / 0.34).powi(2) + (u / 0.125).powi(2);
                        let bulge_env = exp_neg_with(exp_lut, bulge_d2 * 1.55);

                        // 1. Subtle deep sapphire outer galactic halo (kept dark so space stays rich black).
                        let halo_i = halo_env * (0.20 + 0.46 * c_curve) * (0.28 + 0.72 * clear);
                        if halo_i > 0.002 {
                            c = screen(c, palette::scale(mw_arm_col, halo_i * 0.28));
                        }

                        // 2. Crisp high-contrast star-cloud ridges sculpted sharply by Great Rift dark dust.
                        let clear_sharp = clear * clear;
                        let cloud_i = (arm_env * 0.62 + core_band * 0.72) * clumpy * clear_sharp;
                        if cloud_i > 0.002 {
                            let star_cloud_tint = mix(mw_cloud_col, mw_bulge_col, (bulge_env * 0.76).clamp(0.0, 0.82));
                            c = screen(c, palette::scale(star_cloud_tint, cloud_i * 0.34));
                        }

                        // 3. Rich golden-amber Sagittarius core glow cut dramatically by the pitch-black rift.
                        let bulge_i = bulge_env * (0.34 + 0.82 * clumpy) * (0.06 + 0.94 * clear_sharp);
                        if bulge_i > 0.002 {
                            c = screen(c, palette::scale(mw_bulge_col, bulge_i * 0.30));
                        }

                        // 4. Subtle warm dark-dust scattering along the rift rim.
                        let dust_rim = (1.0 - clear) * clear * 4.0 * arm_env;
                        if dust_rim > 0.03 {
                            c = screen(c, palette::scale(mw_dust_amber, dust_rim * 0.16));
                        }

                        // 5. Subtle H-II emission knots tucked along crisp dust edges.
                        let hii_patch = smoothstep(0.68, 0.88, fine_n) * smoothstep(0.54, 0.82, cloud_n);
                        let hii_rose_i = core_band * hii_patch * clear_sharp * (0.45 + 0.55 * bulge_env);
                        if hii_rose_i > 0.004 {
                            c = screen(c, palette::scale(mw_hii_rose, hii_rose_i * 0.22));
                        }
                        let hii_cyan_n = mw_noise2(v * 7.8 + 8.4, u * 13.0 - 6.2);
                        let hii_cyan_i = arm_env * smoothstep(0.72, 0.92, hii_cyan_n) * clear_sharp * (1.0 - bulge_env * 0.6);
                        if hii_cyan_i > 0.004 {
                            c = screen(c, palette::scale(mw_hii_cyan, hii_cyan_i * 0.14));
                        }

                        // Deep pitch-black absorption in the Great Rift molecular dust canyons.
                        if clear < 0.90 {
                            let ext = 1.0 - (1.0 - clear) * arm_env * 0.80;
                            c = palette::scale(c, ext);
                        }
                    }
                    *dst = c;
                }
                let strip = (y / STAR_STRIP).min(n_strips.saturating_sub(1));
                for &si in &strip_stars[strip] {
                    let st = &bg_stars[si as usize];
                    let sdy = py - st.sy;
                    let ady = sdy.abs();
                    if ady > st.reach {
                        continue;
                    }
                    let xa = (st.sx - st.reach).floor().max(0.0) as usize;
                    let xb = ((st.sx + st.reach).ceil() as usize).min(iw);
                    for (x, p) in acc.iter_mut().enumerate().take(xb).skip(xa) {
                        let sdx = x as f32 + 0.5 - st.sx;
                        let d2 = sdx * sdx + sdy * sdy;
                        let mut v = exp_neg_with(exp_lut, d2 * st.inv_r2) * st.lum;
                        if st.flare > 0.0 {
                            let adx = sdx.abs();
                            if ady < 0.85 && adx < st.flare {
                                v += (1.0 - adx / st.flare).powi(2) * (1.0 - ady / 0.85) * st.lum * 0.32;
                            } else if adx < 0.85 && ady < st.flare {
                                v += (1.0 - ady / st.flare).powi(2) * (1.0 - adx / 0.85) * st.lum * 0.32;
                            }
                        }
                        if v > 0.003 {
                            *p = screen(*p, palette::scale(st.col, v.min(1.0)));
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
        if parts == 1 {
            (0..jobs.len()).for_each(job);
        } else {
            pool.run(jobs.len(), &job);
        }
        true
    }

    /// Bake static `back_orbits` into `self.backdrop_orbits` and build per-tile CSR for `front_orbits`.
    /// Rebuilt ONLY when `(BackdropKey, CamSig)` changes (0 ms/frame on steady-state frames!).
    fn ensure_orbits(&mut self, key: BackdropKey, cur_cam_sig: CamSig, cam: &Camera, theme: &SpaceTheme) {
        if self.orbit_cache_key == Some((key, cur_cam_sig)) {
            return;
        }
        let (w, h) = (key.w, key.h);
        let (iw, ih) = (w as usize, h as usize);
        let stride = iw * 4;
        let n_tiles = self.tiles_x * self.tiles_y;

        self.backdrop_orbits.resize(stride * ih, 255);
        self.backdrop_orbits.copy_from_slice(&self.backdrop);
        self.cur_orbit_dirty.fill(0);

        let ks = (cam.scale / 1080.0).sqrt();
        let (sun_sx, sun_sy, _, sun_persp) = cam.project([0.0, 0.0, 0.0]);
        let sun_r_px = SUN_WORLD_RADIUS * sun_persp * cam.scale;

        let mut back_orbits = Vec::with_capacity(650);
        self.cached_front_orbits.clear();
        let mut pts = Vec::with_capacity(ORBIT_SEGMENTS_OUTER + 1);

        if self.show_orbits {
        for (pi, spec) in PLANETS.iter().enumerate() {
            let segs = if pi < 4 { ORBIT_SEGMENTS_INNER } else { ORBIT_SEGMENTS_OUTER };
            let orb_col = mix(rgb_u8(spec.orbit_tint), theme.orbit_tint, 0.62);
            let hw = ((if pi == 8 { 0.82 } else { 0.68 }) * ks).max(0.45);
            pts.clear();
            for si in 0..=segs {
                let ea = si as f32 * TAU / segs as f32;
                let wp = kepler_point(spec, ea);
                let (sx, sy, vz, _) = cam.project(wp);
                pts.push((sx, sy, vz));
            }
            for w2 in pts.windows(2) {
                let ((ax, ay, az), (bx, by, bz)) = (w2[0], w2[1]);
                let vz_mid = 0.5 * (az + bz);
                let mx = 0.5 * (ax + bx) - sun_sx;
                let my = 0.5 * (ay + by) - sun_sy;
                let d_sun = (mx * mx + my * my).sqrt();
                let sun_fade = smoothstep(sun_r_px * 0.92, sun_r_px * 1.75, d_sun);
                let base_a = if pi == 8 { 0.18 } else { 0.135 };
                let depth_a = if vz_mid >= 0.0 {
                    base_a * (1.05 + 0.35 * (vz_mid / spec.a).clamp(0.0, 1.0)) * (0.28 + 0.72 * sun_fade)
                } else {
                    base_a * (0.52 + 0.28 * (1.0 + vz_mid / spec.a).clamp(0.0, 1.0)) * sun_fade
                };
                let seg = SolarPrim::OrbitSeg {
                    ax,
                    ay,
                    bx,
                    by,
                    hw,
                    c0: orb_col,
                    c1: orb_col,
                    a0: depth_a,
                    a1: depth_a,
                };
                if vz_mid < 0.0 {
                    back_orbits.push(seg);
                } else {
                    self.cached_front_orbits.push(seg);
                }
            }
        }
        }

        // Bin & bake back_orbits directly into self.backdrop_orbits!
        let mut back_heads = vec![-1i32; n_tiles];
        let mut back_nodes: Vec<(u16, i32)> = Vec::with_capacity(back_orbits.len() * 3);
        for (si, seg) in back_orbits.iter().enumerate().rev() {
            let Some(box_r) = seg.aabb(w, h) else { continue };
            let tx0 = (box_r.x0 as usize / TILE).min(self.tiles_x - 1);
            let tx1 = ((box_r.x1 as usize - 1) / TILE).min(self.tiles_x - 1);
            let ty0 = (box_r.y0 as usize / TILE).min(self.tiles_y - 1);
            let ty1 = ((box_r.y1 as usize - 1) / TILE).min(self.tiles_y - 1);
            for ty in ty0..=ty1 {
                let y0 = (ty * TILE) as i32;
                let y1 = ((ty + 1) * TILE).min(ih) as i32;
                for tx in tx0..=tx1 {
                    let x0 = (tx * TILE) as i32;
                    let x1 = ((tx + 1) * TILE).min(iw) as i32;
                    if !seg.touches_tile(x0, y0, x1, y1) {
                        continue;
                    }
                    let tid = ty * self.tiles_x + tx;
                    let idx = back_nodes.len() as i32;
                    back_nodes.push((si as u16, back_heads[tid]));
                    back_heads[tid] = idx;
                    self.cur_orbit_dirty[tid] = 1;
                }
            }
        }

        let exp_lut = exp_neg_lut();
        let tiles_x = self.tiles_x;
        let tiles_y = self.tiles_y;
        let pool = live_pool();
        let rows_per_part = if ih < 128 {
            tiles_y
        } else {
            tiles_y.div_ceil((pool.workers() * 2).max(1)).max(1)
        };
        let mut spans = Vec::new();
        let mut ty_s = 0;
        while ty_s < tiles_y {
            let ty_e = (ty_s + rows_per_part).min(tiles_y);
            let y0 = ty_s * TILE;
            let y1 = (ty_e * TILE).min(ih);
            if y0 < y1 {
                spans.push((y0, y1));
            }
            ty_s = ty_e;
        }
        let jobs = split_rows(&mut self.backdrop_orbits, stride, &spans);
        let bake_job = |part_idx: usize| {
            let mut g = lock(&jobs[part_idx]);
            let (cy0, cy1, ref mut chunk) = *g;
            let tya = cy0 / TILE;
            let tyb = cy1.div_ceil(TILE).min(tiles_y);
            for ty in tya..tyb {
                let y0 = (ty * TILE).max(cy0) as i32;
                let y1 = ((ty + 1) * TILE).min(cy1) as i32;
                let base = ty * tiles_x;
                for tx in 0..tiles_x {
                    let mut cur = back_heads[base + tx];
                    if cur < 0 {
                        continue;
                    }
                    let tile_rect = DirtyRect {
                        x0: (tx * TILE) as i32,
                        y0,
                        x1: ((tx + 1) * TILE).min(iw) as i32,
                        y1,
                    };
                    while cur >= 0 {
                        let (si, next) = back_nodes[cur as usize];
                        back_orbits[si as usize].draw(chunk, stride, cy0 as i32, tile_rect, theme, None, exp_lut);
                        cur = next;
                    }
                }
            }
        };
        if jobs.len() == 1 {
            bake_job(0);
        } else {
            pool.run(jobs.len(), &bake_job);
        }
        drop(jobs);

        // Build per-tile CSR for cached_front_orbits (ascending order per tile).
        let mut counts = vec![0u32; n_tiles];
        let mut pairs: Vec<(u32, u16)> = Vec::with_capacity(self.cached_front_orbits.len() * 3);
        for (si, seg) in self.cached_front_orbits.iter().enumerate() {
            let Some(box_r) = seg.aabb(w, h) else { continue };
            let tx0 = (box_r.x0 as usize / TILE).min(tiles_x - 1);
            let tx1 = ((box_r.x1 as usize - 1) / TILE).min(tiles_x - 1);
            let ty0 = (box_r.y0 as usize / TILE).min(tiles_y - 1);
            let ty1 = ((box_r.y1 as usize - 1) / TILE).min(tiles_y - 1);
            for ty in ty0..=ty1 {
                let y0 = (ty * TILE) as i32;
                let y1 = ((ty + 1) * TILE).min(ih) as i32;
                for tx in tx0..=tx1 {
                    let x0 = (tx * TILE) as i32;
                    let x1 = ((tx + 1) * TILE).min(iw) as i32;
                    if !seg.touches_tile(x0, y0, x1, y1) {
                        continue;
                    }
                    let tid = ty * tiles_x + tx;
                    counts[tid] += 1;
                    pairs.push((tid as u32, si as u16));
                    self.cur_orbit_dirty[tid] = 1;
                }
            }
        }
        self.front_orbit_offsets.clear();
        self.front_orbit_offsets.resize(n_tiles + 1, 0);
        let mut acc = 0u32;
        for tid in 0..n_tiles {
            self.front_orbit_offsets[tid] = acc;
            acc += counts[tid];
        }
        self.front_orbit_offsets[n_tiles] = acc;
        self.front_orbit_ids.clear();
        self.front_orbit_ids.resize(acc as usize, 0);
        let mut write_pos = self.front_orbit_offsets[..n_tiles].to_vec();
        for (tid, si) in pairs {
            let pos = write_pos[tid as usize] as usize;
            self.front_orbit_ids[pos] = si;
            write_pos[tid as usize] += 1;
        }

        self.orbit_cache_key = Some((key, cur_cam_sig));
    }

    fn build_primitives(&self, w: u32, h: u32, phase: f32, cam: &Camera, theme: &SpaceTheme) -> (Vec<DynPrim>, usize) {
        let (wf, hf) = (w as f32, h as f32);
        let ks = (cam.scale / 1080.0).sqrt();
        let (sun_sx, sun_sy, _, sun_persp) = cam.project([0.0, 0.0, 0.0]);
        let sun_r_px = SUN_WORLD_RADIUS * sun_persp * cam.scale;

        struct DepthBody {
            vz: f32,
            item: DynPrim,
        }
        let mut back_bodies: Vec<DepthBody> = Vec::with_capacity(210);
        let mut front_bodies: Vec<DepthBody> = Vec::with_capacity(210);
        let mut push_body = |vz: f32, prim: SolarPrim, sig: u64, ring_only_sig: u64| {
            let item = DynPrim { prim, sig, ring_only_sig };
            if vz < 0.0 {
                back_bodies.push(DepthBody { vz, item });
            } else {
                front_bodies.push(DepthBody { vz, item });
            }
        };

        // Main Asteroid Belt between Mars (0.278) and Jupiter (0.438)
        if self.show_asteroids {
            for i in 0..ASTEROID_COUNT {
                let r_orbit = 0.322 + 0.048 * rnd(i, 100);
                let turns = 3 + (hash32(i ^ 0x55aa) % 2) as i32;
                let n_ast_bins = (turns as f32 * TAU * r_orbit * cam.scale * 12.0).round().max(4000.0) as u32;
                let (ast_bin, ast_phase) = quant_phase_bin(phase, n_ast_bins);
                let ang0 = rnd(i, 101) * TAU;
                let ang = ang0 + ast_phase * (turns as f32 * TAU / 1000.0);
                let inc_z = (rnd(i, 102) - 0.5) * 0.028 * r_orbit;
                let (sa, ca) = ang.sin_cos();
                let wp = [r_orbit * ca, r_orbit * sa, inc_z];
                let (sx, sy, vz, persp) = cam.project(wp);
                let l_cam = cam.world_to_cam(norm3([-wp[0], -wp[1], -wp[2]]));
                let rad = (0.0010 + 0.0013 * rnd(i, 103)) * persp * cam.scale;
                let shade = 0.68 + 0.32 * rnd(i, 104);
                let base_lit = palette::scale(hex(0xd6c9b8), shade);
                let base_dark = palette::scale(hex(0x201e1f), shade);
                let (lit_col, dark_col) = if theme.ambient_mix > 0.0 {
                    (
                        mix(base_lit, palette::scale(theme.orbit_tint, shade), (theme.ambient_mix * 1.6).min(0.55)),
                        mix(base_dark, palette::scale(theme.ambient_tint, shade * 0.45), theme.ambient_mix),
                    )
                } else {
                    (base_lit, base_dark)
                };
                let sig = pack_sig(2, u64::from(i), ast_bin, 0);
                push_body(
                    vz,
                    SolarPrim::Asteroid {
                        cx: sx,
                        cy: sy,
                        r: rad.max(0.75),
                        lit_col,
                        dark_col,
                        lx: l_cam[0],
                        ly: l_cam[1],
                        seed: rnd(i, 105) * TAU,
                    },
                    sig,
                    sig,
                );
            }
        }

        // All 9 Planets + Moons
        for (pi, spec) in PLANETS.iter().enumerate() {
            let n_orb_bins = (spec.orb_turns_1000.unsigned_abs() as f32 * TAU * spec.a * cam.scale * 16.0)
                .round()
                .max(4000.0) as u32;
            let (orb_bin, orb_phase) = quant_phase_bin(phase, n_orb_bins);
            let wp = planet_world_pos(spec, orb_phase);
            let (cx, cy, vz, persp) = cam.project(wp);
            let r_px = spec.radius * persp * cam.scale;
            let l_world = norm3([-wp[0], -wp[1], -wp[2]]);
            let l_cam = cam.world_to_cam(l_world);
            let half_cam = norm3(add3(l_cam, [0.0, 0.0, 1.0]));

            let n_spin_bins = (spec.spin_turns_1000.unsigned_abs() as f32 * TAU * (spec.radius * cam.scale) * 8.0)
                .round()
                .max(4000.0) as u32;
            let (spin_bin, spin_phase) = quant_phase_bin(phase, n_spin_bins);
            let spin_rad = spec.spin0_deg.to_radians() + spin_phase * (spec.spin_turns_1000 as f32 * TAU / 1000.0);
            let (wu, wv, wn) = planet_spin_frame(spec.obliquity_deg, spec.tilt_az_deg, spin_rad);
            let u_cam = cam.world_to_cam(wu);
            let v_cam = cam.world_to_cam(wv);
            let n_cam = cam.world_to_cam(wn);

            let (cu_cam, cv_cam, cloud_bin) = if spec.kind == PlanetKind::Earth {
                let n_cloud_bins = ((spec.spin_turns_1000 + 32).unsigned_abs() as f32
                    * TAU
                    * (spec.radius * cam.scale)
                    * 8.0)
                    .round()
                    .max(4000.0) as u32;
                let (c_bin, c_phase) = quant_phase_bin(phase, n_cloud_bins);
                let cloud_spin = spec.spin0_deg.to_radians()
                    + 0.7
                    + c_phase * ((spec.spin_turns_1000 + 32) as f32 * TAU / 1000.0);
                let (cwu, cwv, _) =
                    planet_spin_frame(spec.obliquity_deg, spec.tilt_az_deg, cloud_spin);
                (cam.world_to_cam(cwu), cam.world_to_cam(cwv), c_bin)
            } else {
                (u_cam, v_cam, 0)
            };

            let full_sig = splitmix64(pack_sig(3, pi as u64, orb_bin, spin_bin) ^ u64::from(cloud_bin));
            let ring_only_sig = pack_sig(7, pi as u64, orb_bin, 0);
            push_body(
                vz,
                SolarPrim::Planet {
                    kind: spec.kind,
                    cx,
                    cy,
                    r_px,
                    l_cam,
                    half_cam,
                    u_cam,
                    v_cam,
                    n_cam,
                    cu_cam,
                    cv_cam,
                    atmo_col: rgb_u8(spec.atmo_col),
                    atmo_strength: spec.atmo_strength,
                    ring: spec.ring,
                },
                full_sig,
                ring_only_sig,
            );

            // Moons attached cleanly in 3D space around parent planets!
            match spec.kind {
                PlanetKind::Earth => {
                    push_moon(
                        cam,
                        wp,
                        orb_bin,
                        0.030,
                        0.0046,
                        5.1,
                        20.0,
                        45,
                        0.6,
                        phase,
                        MoonStyle::Luna,
                        &mut push_body,
                    );
                }
                PlanetKind::Jupiter => {
                    push_moon(cam, wp, orb_bin, 0.049, 0.0038, 1.8, 10.0, 28, 2.1, phase, MoonStyle::Io, &mut push_body);
                    push_moon(cam, wp, orb_bin, 0.058, 0.0034, 2.2, 45.0, 20, 2.6, phase, MoonStyle::Europa, &mut push_body);
                    push_moon(cam, wp, orb_bin, 0.068, 0.0048, 1.5, 90.0, 14, 4.1, phase, MoonStyle::Ganymede, &mut push_body);
                }
                PlanetKind::Saturn => {
                    push_moon(cam, wp, orb_bin, 0.076, 0.0045, 26.7, 180.0, 18, 1.4, phase, MoonStyle::Titan, &mut push_body);
                }
                PlanetKind::Pluto => {
                    push_moon(cam, wp, orb_bin, 0.021, 0.0042, 18.0, 70.0, 35, 2.8, phase, MoonStyle::Charon, &mut push_body);
                }
                _ => {}
            }
        }

        back_bodies.sort_by(|a, b| a.vz.total_cmp(&b.vz));
        front_bodies.sort_by(|a, b| a.vz.total_cmp(&b.vz));

        // Subtle twinkling foreground stars behind everything.
        let mut out = Vec::with_capacity(
            TWINKLE_STAR_COUNT as usize + back_bodies.len() + 2 + front_bodies.len(),
        );
        for i in 0..TWINKLE_STAR_COUNT {
            let sx = (0.02 + 0.96 * rnd(i, 210)) * wf;
            let sy = (0.02 + 0.96 * rnd(i, 211)) * hf;
            let ph0 = rnd(i, 212) * TAU;
            let freq = (10 + (hash32(i ^ 0x7711) % 14)) as f32 * TAU / 1000.0;
            let tw = 0.62 + 0.38 * (phase * freq * 30.0 + ph0).sin();
            let base_r = (0.52 + 0.68 * rnd(i, 213).powf(2.6)) * ks;
            let col = theme.star_tints[(hash32(i.wrapping_add(7)) % 4) as usize];
            let flare = if i % 11 == 0 { (4.2 * ks).max(2.4) } else { 0.0 };
            let raw_alpha = (0.42 + 0.50 * rnd(i, 214)) * tw;
            let alpha_q_u32 = (raw_alpha * 255.0).round().clamp(0.0, 255.0) as u32;
            let alpha_q = alpha_q_u32 as f32 * (1.0 / 255.0);
            let sig = pack_sig(1, u64::from(i), alpha_q_u32, 0);
            out.push(DynPrim {
                prim: SolarPrim::StarDot {
                    cx: sx,
                    cy: sy,
                    r: base_r.max(0.65),
                    core_col: [255.0, 253.0, 248.0],
                    halo_col: col,
                    alpha: alpha_q,
                    flare,
                },
                sig,
                ring_only_sig: sig,
            });
        }

        out.extend(back_bodies.into_iter().map(|b| b.item));

        // Central Blazing Animated Sun (split into SunCorona + SunDisk with independent quantized bins)
        let n_plasma_bins = 48_000u32;
        let (plasma_bin, plasma_phase) = quant_phase_bin(phase, n_plasma_bins);
        let plasma_t = plasma_phase * (16.0 * TAU / 1000.0);

        let n_sun_spin_bins = (12.0 * TAU * sun_r_px * 8.0).round().max(4000.0) as u32;
        let (sun_spin_bin, sun_spin_phase) = quant_phase_bin(phase, n_sun_spin_bins);
        let solar_spin = sun_spin_phase * (12.0 * TAU / 1000.0);
        let (su, sv, sn) = planet_spin_frame(7.25, 15.0, solar_spin);
        let corona_col = if theme.ambient_mix > 0.0 {
            mix(hex(0xff9224), theme.orbit_tint, 0.16)
        } else {
            hex(0xff9224)
        };
        let corona_sig = pack_sig(5, 0, plasma_bin, 0);
        out.push(DynPrim {
            prim: SolarPrim::SunCorona {
                cx: sun_sx,
                cy: sun_sy,
                r_px: sun_r_px,
                corona_col,
                plasma_t,
            },
            sig: corona_sig,
            ring_only_sig: corona_sig,
        });
        let disk_sig = pack_sig(6, 0, plasma_bin, sun_spin_bin);
        out.push(DynPrim {
            prim: SolarPrim::SunDisk {
                cx: sun_sx,
                cy: sun_sy,
                r_px: sun_r_px,
                u_cam: cam.world_to_cam(su),
                v_cam: cam.world_to_cam(sv),
                n_cam: cam.world_to_cam(sn),
                plasma_t,
            },
            sig: disk_sig,
            ring_only_sig: disk_sig,
        });

        let front_body_start = out.len();
        out.extend(front_bodies.into_iter().map(|b| b.item));
        (out, front_body_start)
    }

    pub fn render_bgra(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32) {
        let _ = self.render_bgra_dirty(dst, w, h, phase, false);
    }

    // Tile rows index several per-tile tables in step; index loops read clearest here.
    #[allow(clippy::needless_range_loop)]
    pub fn render_bgra_dirty(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32, incremental: bool) -> LiveDirty {
        let phase = phase.rem_euclid(1000.0);
        let (iw, ih) = (w as usize, h as usize);
        if iw == 0 || ih == 0 || dst.len() < iw * ih * 4 {
            return LiveDirty::Full;
        }
        let key = self.key_for(w, h, phase);
        let rebuilt = self.ensure_backdrop(key);
        let theme = SpaceTheme::for_backdrop(self.color, self.accent, key.hue_step);
        let cam = Camera::from_pointer(w, h, self.pointer, self.user_yaw_rad, self.user_pitch_rad);
        let (psx, psy, psa) = self.pointer.sig();
        let cur_cam_sig: CamSig = (
            psx,
            psy,
            psa,
            self.user_yaw_rad.to_bits(),
            self.user_pitch_rad.to_bits(),
        );
        self.ensure_orbits(key, cur_cam_sig, &cam, &theme);

        let (prims, front_body_start) = self.build_primitives(w, h, phase, &cam, &theme);

        let n_tiles = self.tiles_x * self.tiles_y;
        self.cur_dyn_dirty.fill(0);
        self.cur_tile_sig.fill((0, 0));
        self.heads.fill(-1);
        self.nodes.clear();
        if self.nodes.capacity() < prims.len() * 4 {
            self.nodes.reserve(prims.len() * 4);
        }

        // Push in reverse order so linked-list traversal matches ascending Z-order.
        for (pi, dp) in prims.iter().enumerate().rev() {
            let sp = &dp.prim;
            let Some(box_r) = sp.aabb(w, h) else { continue };
            let tx0 = (box_r.x0 as usize / TILE).min(self.tiles_x - 1);
            let tx1 = ((box_r.x1 as usize - 1) / TILE).min(self.tiles_x - 1);
            let ty0 = (box_r.y0 as usize / TILE).min(self.tiles_y - 1);
            let ty1 = ((box_r.y1 as usize - 1) / TILE).min(self.tiles_y - 1);
            let is_ringed = matches!(sp, SolarPrim::Planet { ring: Some(_), .. });
            for ty in ty0..=ty1 {
                let y0 = (ty * TILE) as i32;
                let y1 = ((ty + 1) * TILE).min(ih) as i32;
                for tx in tx0..=tx1 {
                    let x0 = (tx * TILE) as i32;
                    let x1 = ((tx + 1) * TILE).min(iw) as i32;
                    if !sp.touches_tile(x0, y0, x1, y1) {
                        continue;
                    }
                    let tid = ty * self.tiles_x + tx;
                    let node_idx = self.nodes.len() as i32;
                    self.nodes.push((pi as u32, self.heads[tid]));
                    self.heads[tid] = node_idx;
                    self.cur_dyn_dirty[tid] = 1;
                    let h = if is_ringed && !sp.touches_globe(x0, y0, x1, y1) {
                        dp.ring_only_sig
                    } else {
                        dp.sig
                    };
                    mix_tile_sig(&mut self.cur_tile_sig[tid], h);
                }
            }
        }

        let cam_or_hue_changed =
            self.prev_cam_sig != Some(cur_cam_sig) || self.prev_hue_step != Some(key.hue_step);
        let inc = incremental && !rebuilt && self.has_prev_frame && self.prev_tile_sig.len() == n_tiles;

        let tile_dirty = |tid: usize| -> bool {
            self.cur_tile_sig[tid] != self.prev_tile_sig[tid]
                || (cam_or_hue_changed
                    && (self.cur_dyn_dirty[tid] != 0
                        || self.prev_dyn_dirty[tid] != 0
                        || self.cur_orbit_dirty[tid] != 0
                        || self.prev_orbit_dirty[tid] != 0))
        };

        let mut rects = Vec::new();
        let mut dirty_px = 0i64;
        let mut row_dirty_px = vec![0i64; self.tiles_y];
        if inc {
            for ty in 0..self.tiles_y {
                let y0 = (ty * TILE) as i32;
                let y1 = ((ty + 1) * TILE).min(ih) as i32;
                let row_h = i64::from(y1 - y0);
                let base = ty * self.tiles_x;
                let mut tx = 0;
                while tx < self.tiles_x {
                    if !tile_dirty(base + tx) {
                        tx += 1;
                        continue;
                    }
                    let start = tx;
                    while tx < self.tiles_x && tile_dirty(base + tx) {
                        tx += 1;
                    }
                    let x0 = (start * TILE) as i32;
                    let x1 = (tx * TILE).min(iw) as i32;
                    let area = i64::from(x1 - x0) * row_h;
                    dirty_px += area;
                    row_dirty_px[ty] += area;
                    rects.push(DirtyRect { x0, y0, x1, y1 });
                }
            }
        } else {
            for ty in 0..self.tiles_y {
                let y0 = ty * TILE;
                let y1 = ((ty + 1) * TILE).min(ih);
                row_dirty_px[ty] = (iw * (y1 - y0)) as i64;
            }
        }

        let stride = iw * 4;
        let work = if inc { dirty_px } else { (iw * ih) as i64 };
        let textures = solar_textures();
        let exp_lut = exp_neg_lut();

        let backdrop = &self.backdrop_orbits;
        let prev_sig = &self.prev_tile_sig;
        let cur_sig = &self.cur_tile_sig;
        let prev_dyn = &self.prev_dyn_dirty;
        let cur_dyn = &self.cur_dyn_dirty;
        let prev_orb = &self.prev_orbit_dirty;
        let cur_orb = &self.cur_orbit_dirty;
        let heads = &self.heads;
        let nodes = &self.nodes;
        let front_orbits = &self.cached_front_orbits;
        let front_offs = &self.front_orbit_offsets;
        let front_ids = &self.front_orbit_ids;
        let tiles_x = self.tiles_x;
        let tiles_y = self.tiles_y;

        let render_band = |cy0: usize, cy1: usize, chunk: &mut [u8]| {
            if !inc {
                chunk.copy_from_slice(&backdrop[cy0 * stride..cy1 * stride]);
            }
            let tya = cy0 / TILE;
            let tyb = cy1.div_ceil(TILE).min(tiles_y);
            for ty in tya..tyb {
                if inc && row_dirty_px[ty] == 0 {
                    continue;
                }
                let y0 = (ty * TILE).max(cy0);
                let y1 = ((ty + 1) * TILE).min(cy1);
                let base = ty * tiles_x;
                let dirty_at = |tid: usize| -> bool {
                    cur_sig[tid] != prev_sig[tid]
                        || (cam_or_hue_changed
                            && (cur_dyn[tid] != 0
                                || prev_dyn[tid] != 0
                                || cur_orb[tid] != 0
                                || prev_orb[tid] != 0))
                };
                if inc {
                    let mut tx = 0;
                    while tx < tiles_x {
                        if !dirty_at(base + tx) {
                            tx += 1;
                            continue;
                        }
                        let start = tx;
                        while tx < tiles_x && dirty_at(base + tx) {
                            tx += 1;
                        }
                        let xa = start * TILE * 4;
                        let xb = (tx * TILE).min(iw) * 4;
                        for y in y0..y1 {
                            let dsto = (y - cy0) * stride;
                            let srco = y * stride;
                            chunk[dsto + xa..dsto + xb].copy_from_slice(&backdrop[srco + xa..srco + xb]);
                        }
                    }
                }
                for tx in 0..tiles_x {
                    let tid = base + tx;
                    if inc && !dirty_at(tid) {
                        continue;
                    }
                    let mut cur = heads[tid];
                    let fo0 = front_offs[tid] as usize;
                    let fo1 = front_offs[tid + 1] as usize;
                    if cur < 0 && fo0 == fo1 {
                        continue;
                    }
                    let tile_rect = DirtyRect {
                        x0: (tx * TILE) as i32,
                        y0: y0 as i32,
                        x1: ((tx + 1) * TILE).min(iw) as i32,
                        y1: y1 as i32,
                    };
                    let mut front_drawn = fo0 == fo1;
                    while cur >= 0 {
                        let (si, next) = nodes[cur as usize];
                        let siu = si as usize;
                        if !front_drawn && siu >= front_body_start {
                            for &fid in &front_ids[fo0..fo1] {
                                front_orbits[fid as usize].draw(
                                    chunk,
                                    stride,
                                    cy0 as i32,
                                    tile_rect,
                                    &theme,
                                    None,
                                    exp_lut,
                                );
                            }
                            front_drawn = true;
                        }
                        prims[siu].prim.draw(chunk, stride, cy0 as i32, tile_rect, &theme, textures, exp_lut);
                        cur = next;
                    }
                    if !front_drawn {
                        for &fid in &front_ids[fo0..fo1] {
                            front_orbits[fid as usize].draw(
                                chunk,
                                stride,
                                cy0 as i32,
                                tile_rect,
                                &theme,
                                None,
                                exp_lut,
                            );
                        }
                    }
                }
            }
        };

        let pool = live_pool();
        if work == 0 {
            // Nothing dirty at all!
        } else if work < POOL_MIN_PX || ih < 128 {
            render_band(0, ih, &mut dst[..ih * stride]);
        } else {
            let max_parts = ((work / 65_000) as usize).clamp(2, (pool.workers() * 2).max(2));
            let target_per = (work / max_parts as i64).max(1);
            let mut spans = Vec::with_capacity(max_parts);
            let mut ty_s = 0usize;
            while ty_s < tiles_y {
                let mut acc_px = 0i64;
                let mut ty_e = ty_s;
                while ty_e < tiles_y {
                    acc_px += row_dirty_px[ty_e];
                    ty_e += 1;
                    if acc_px >= target_per && spans.len() + 1 < max_parts {
                        break;
                    }
                }
                let y0 = ty_s * TILE;
                let y1 = (ty_e * TILE).min(ih);
                if y0 < y1 {
                    spans.push((y0, y1));
                }
                ty_s = ty_e;
            }
            if spans.len() <= 1 {
                render_band(0, ih, &mut dst[..ih * stride]);
            } else {
                let jobs = split_rows(&mut dst[..ih * stride], stride, &spans);
                let job = |part_idx: usize| {
                    let mut g = lock(&jobs[part_idx]);
                    let (cy0, cy1, ref mut chunk) = *g;
                    render_band(cy0, cy1, chunk);
                };
                pool.run(jobs.len(), &job);
            }
        }

        self.has_prev_frame = true;
        self.prev_tile_sig.copy_from_slice(&self.cur_tile_sig);
        self.prev_dyn_dirty.copy_from_slice(&self.cur_dyn_dirty);
        self.prev_orbit_dirty.copy_from_slice(&self.cur_orbit_dirty);
        self.prev_cam_sig = Some(cur_cam_sig);
        self.prev_hue_step = Some(key.hue_step);
        if inc {
            LiveDirty::Rects(rects)
        } else {
            LiveDirty::Full
        }
    }
}

#[inline(always)]
fn rgb_u8(c: [u8; 3]) -> Rgb {
    [f32::from(c[0]), f32::from(c[1]), f32::from(c[2])]
}

#[allow(clippy::too_many_arguments)]
fn push_moon(
    cam: &Camera,
    parent_wp: Vec3,
    parent_orb_bin: u32,
    orbit_r: f32,
    moon_r: f32,
    inc_deg: f32,
    asc_deg: f32,
    turns_1000: i32,
    m0: f32,
    phase: f32,
    style: MoonStyle,
    push: &mut dyn FnMut(f32, SolarPrim, u64, u64),
) {
    let n_moon_bins = (turns_1000.unsigned_abs() as f32 * TAU * orbit_r * cam.scale * 16.0)
        .round()
        .max(4000.0) as u32;
    let (moon_bin, moon_phase) = quant_phase_bin(phase, n_moon_bins);
    let ang = m0 + moon_phase * (turns_1000 as f32 * TAU / 1000.0);
    let (sa, ca) = ang.sin_cos();
    let (si, ci) = inc_deg.to_radians().sin_cos();
    let (so, co) = asc_deg.to_radians().sin_cos();
    let x2 = orbit_r * ca;
    let y2 = orbit_r * sa * ci;
    let z2 = orbit_r * sa * si;
    let mp = [
        parent_wp[0] + x2 * co - y2 * so,
        parent_wp[1] + x2 * so + y2 * co,
        parent_wp[2] + z2,
    ];
    let (cx, cy, vz, persp) = cam.project(mp);
    let l_world = norm3([-mp[0], -mp[1], -mp[2]]);
    let l_cam = cam.world_to_cam(l_world);
    let half_cam = norm3(add3(l_cam, [0.0, 0.0, 1.0]));
    let (wu, wv, wn) = planet_spin_frame(inc_deg, asc_deg, ang);
    let u_cam = cam.world_to_cam(wu);
    let v_cam = cam.world_to_cam(wv);
    let n_cam = cam.world_to_cam(wn);
    let sig = pack_sig(4, style as u64, parent_orb_bin, moon_bin);
    push(
        vz,
        SolarPrim::Planet {
            kind: PlanetKind::Moon(style),
            cx,
            cy,
            r_px: moon_r * persp * cam.scale,
            l_cam,
            half_cam,
            u_cam,
            v_cam,
            n_cam,
            cu_cam: u_cam,
            cv_cam: v_cam,
            atmo_col: [0.0; 3],
            atmo_strength: 0.0,
            ring: None,
        },
        sig,
        sig,
    );
}

// ---------------------------------------------------------------------------
// Unit Tests, Physics/Visibility Verification & 1080p Preview/4K Bench
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::super::{coalesce_present_strips, MAX_PRESENT_STRIPS};
    use super::*;

    #[test]
    fn bayer4_zero_dc_bias_holds() {
        assert_eq!(BAYER4_32.iter().flatten().sum::<i32>(), 0);
        for y in 0..4 {
            for x in 0..4 {
                let bg = quantize_dither(18.5, bayer_f32(x, y));
                let mut px = [bg, bg, bg, 255];
                store_px(&mut px, [f32::from(bg); 3], x as i32, y as i32);
                assert_eq!(px[0], bg);
            }
        }
    }

    #[test]
    fn all_nine_planets_including_pluto_and_earth_moon_stay_in_frame_and_separate() {
        assert_eq!(PLANETS.len(), 9, "Mercury through Pluto = 9 worlds");
        assert_eq!(PLANETS[0].kind, PlanetKind::Mercury);
        assert_eq!(PLANETS[2].kind, PlanetKind::Earth);
        assert_eq!(PLANETS[6].kind, PlanetKind::Uranus);
        assert_eq!(PLANETS[7].kind, PlanetKind::Neptune);
        assert_eq!(PLANETS[8].kind, PlanetKind::Pluto);
        assert!(PLANETS[8].inc_deg > PLANETS[7].inc_deg && PLANETS[8].inc_deg <= 4.0, "Pluto keeps a clean outer orbit outside Neptune without slashing across inner rings");

        // Verify Pluto's 2D projected ellipse stays strictly outside Neptune's ring at every angle.
        let cam0 = Camera::from_pointer(1920, 1080, PointerState::default(), 0.0, 0.0);
        let (sun0_x, sun0_y, _, _) = cam0.project([0.0, 0.0, 0.0]);
        let neptune_pts: Vec<(f32, f32)> = (0..180)
            .map(|i| {
                let (x, y, _, _) = cam0.project(kepler_point(&PLANETS[7], i as f32 * TAU / 180.0));
                (x - sun0_x, y - sun0_y)
            })
            .collect();
        for i in 0..180 {
            let (px, py, _, _) = cam0.project(kepler_point(&PLANETS[8], i as f32 * TAU / 180.0));
            let (dx, dy) = (px - sun0_x, py - sun0_y);
            let p_ang = dy.atan2(dx);
            let p_r = (dx * dx + dy * dy).sqrt();
            let nearest_n = neptune_pts
                .iter()
                .min_by(|a, b| {
                    let da = (a.1.atan2(a.0) - p_ang + std::f32::consts::PI).rem_euclid(TAU) - std::f32::consts::PI;
                    let db = (b.1.atan2(b.0) - p_ang + std::f32::consts::PI).rem_euclid(TAU) - std::f32::consts::PI;
                    da.abs().total_cmp(&db.abs())
                })
                .unwrap();
            let n_r = (nearest_n.0 * nearest_n.0 + nearest_n.1 * nearest_n.1).sqrt();
            assert!(p_r > n_r + 6.0, "Pluto ring ({p_r:.1}) must stay outside Neptune ring ({n_r:.1}) at angle {p_ang:.2}");
        }

        let (w, h) = (1920u32, 1080u32);
        for ptr in [
            PointerState { x: 0.5, y: 0.5, active: false },
            PointerState { x: 0.0, y: 0.0, active: true },
            PointerState { x: 1.0, y: 1.0, active: true },
        ] {
            let cam = Camera::from_pointer(w, h, ptr, 0.0, 0.0);
            for spec in &PLANETS {
                for step in 0..64 {
                    let ea = step as f32 * TAU / 64.0;
                    let (sx, sy, _, persp) = cam.project(kepler_point(spec, ea));
                    let r = spec.radius * persp * cam.scale * 2.3;
                    assert!(
                        sx - r > 0.0 && sx + r < w as f32 && sy - r > 0.0 && sy + r < h as f32,
                        "{:?} clipped at ({sx:.1}, {sy:.1}) r={r:.1} for ptr={ptr:?}",
                        spec.kind
                    );
                }
            }
        }

        // At showcase phase, check every planet center clears the Sun and every other planet cleanly.
        let cam = Camera::from_pointer(w, h, PointerState::default(), 0.0, 0.0);
        let (sun_x, sun_y, _, sun_p) = cam.project([0.0, 0.0, 0.0]);
        let sun_r = SUN_WORLD_RADIUS * sun_p * cam.scale;
        let mut centers = Vec::new();
        for spec in &PLANETS {
            let wp = planet_world_pos(spec, 7.4);
            let (cx, cy, _, persp) = cam.project(wp);
            let r = spec.radius * persp * cam.scale;
            let ds = ((cx - sun_x).powi(2) + (cy - sun_y).powi(2)).sqrt();
            assert!(ds > sun_r + r + 8.0, "{:?} too close to Sun at phase 7.4", spec.kind);
            centers.push((spec.kind, cx, cy, r));
        }
        for i in 0..centers.len() {
            for j in i + 1..centers.len() {
                let d = ((centers[i].1 - centers[j].1).powi(2) + (centers[i].2 - centers[j].2).powi(2)).sqrt();
                assert!(
                    d > centers[i].3 + centers[j].3 + 12.0,
                    "{:?} and {:?} overlap at phase 7.4 (d={d:.1})",
                    centers[i].0,
                    centers[j].0
                );
            }
        }
    }

    #[test]
    fn planets_spin_shade_in_3d_and_saturn_rings_occlude_cleanly() {
        let (w, h) = (1280u32, 720u32);
        let mut eng = SolarSystemEngine::new();
        let mut b0 = vec![0u8; (w * h * 4) as usize];
        let mut b1 = vec![0u8; (w * h * 4) as usize];
        eng.render_bgra(&mut b0, w, h, 4.0);
        eng.render_bgra(&mut b1, w, h, 4.35);
        assert!(b0 != b1, "solar system must animate visibly");
        assert!(b0.as_chunks::<4>().0.iter().all(|p| p[3] == 255));

        assert!(solar_textures().is_some(), "all 13 NASA solar system textures must decode cleanly");

        // Verify NASA Earth geography texture has both continents and oceans, and NASA Jupiter LUT has a bright Equatorial Zone between darker NEB/SEB belts.
        let etex = earth_texture();
        let has_land = etex.iter().any(|p| p[3] > 0.8 && p[1] > p[2]);
        let has_sea = etex.iter().any(|p| p[3] < 0.2 && p[2] > p[0] + 40.0);
        assert!(has_land && has_sea, "Earth texture must contain real continents and blue oceans");
        let jlut = jupiter_lat_lut();
        let ez_luma = luma(jlut[JUPITER_LUT_N / 2]);
        let neb_luma = luma(jlut[(JUPITER_LUT_N as f32 * 0.60) as usize]);
        assert!(ez_luma > neb_luma + 20.0, "Jupiter butter-gold EZ ({ez_luma:.1}) must be brighter than salmon-sienna NEB ({neb_luma:.1})");

        // Check crisp non-black Sun & planet rendering and icon-safe average luma.
        let bright = b0
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[2] > 200 && p[1] > 140)
            .count();
        assert!(bright > 400, "blazing Sun & highlights must shine brightly, got {bright}");
        let mean_luma: f64 = b0
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| 0.2126 * f64::from(p[2]) + 0.7152 * f64::from(p[1]) + 0.0722 * f64::from(p[0]))
            .sum::<f64>()
            / f64::from(w * h);
        assert!(mean_luma < 45.0, "space wallpaper must keep mean luma dark for white desktop icons ({mean_luma:.1})");

        // Verify 3D Sun-facing day/night contrast directly across Earth's disc.
        let cam = Camera::from_pointer(w, h, PointerState::default(), 0.0, 0.0);
        let earth = &PLANETS[2];
        let wp = planet_world_pos(earth, 7.4);
        let (ecx, ecy, _, ep) = cam.project(wp);
        let er = earth.radius * ep * cam.scale;
        let l_cam = cam.world_to_cam(norm3([-wp[0], -wp[1], -wp[2]]));
        let mut buf = vec![0u8; (w * h * 4) as usize];
        eng.render_bgra(&mut buf, w, h, 7.4);
        let sample = |ux: f32, uy: f32| -> u32 {
            let x = (ecx + ux * er * 0.68).round().clamp(0.0, w as f32 - 1.0) as usize;
            let y = (ecy + uy * er * 0.68).round().clamp(0.0, h as f32 - 1.0) as usize;
            let o = (y * w as usize + x) * 4;
            u32::from(buf[o]) + u32::from(buf[o + 1]) + u32::from(buf[o + 2])
        };
        let l_len = (l_cam[0] * l_cam[0] + l_cam[1] * l_cam[1]).sqrt().max(1e-4);
        let (lx, ly) = (l_cam[0] / l_len, l_cam[1] / l_len);
        let day_sum = sample(lx, ly);
        let night_sum = sample(-lx, -ly);
        assert!(
            day_sum > night_sum * 2 + 40,
            "Earth sunlit hemisphere ({day_sum}) must be much brighter than night hemisphere ({night_sum})"
        );

        // Verify Saturn ring spans wider than Saturn's globe along its sunlit major ring ansa.
        let saturn = &PLANETS[5];
        let swp = planet_world_pos(saturn, 7.4);
        let (scx, scy, _, sp) = cam.project(swp);
        let sr = saturn.radius * sp * cam.scale;
        let sl_cam = cam.world_to_cam(norm3([-swp[0], -swp[1], -swp[2]]));
        let (_, _, swn) = planet_spin_frame(saturn.obliquity_deg, saturn.tilt_az_deg, 0.0);
        let sn_cam = cam.world_to_cam(swn);
        let major_len = (sn_cam[0] * sn_cam[0] + sn_cam[1] * sn_cam[1]).sqrt().max(1e-4);
        let (mut mx, mut my) = (sn_cam[1] / major_len, -sn_cam[0] / major_len);
        if mx * sl_cam[0] + my * sl_cam[1] < 0.0 {
            mx = -mx;
            my = -my;
        }
        let ring_x = (scx + mx * sr * 1.72).round() as usize;
        let ring_y = (scy + my * sr * 1.72).round() as usize;
        let o = (ring_y * w as usize + ring_x) * 4;
        assert!(
            u32::from(buf[o + 2]) > 75 && u32::from(buf[o + 1]) > 65,
            "Saturn's wide sunlit ring ansa must be clearly illuminated at ({ring_x}, {ring_y}) -> rgb={:?}",
            &buf[o..o + 3]
        );
    }

    #[test]
    fn incremental_dirty_rects_match_full_render_and_react_to_pointer_and_themes() {
        let (w, h) = (640u32, 360u32);
        let len = (w * h * 4) as usize;
        for color in [LiveColor::Default, LiveColor::HueShift] {
            let mut inc = SolarSystemEngine::new();
            inc.set_color(color, [0, 140, 255]);
            let mut a = vec![0u8; len];
            assert_eq!(inc.render_bgra_dirty(&mut a, w, h, 3.0, true), LiveDirty::Full);
            let mut phase = 3.0f32;
            let mut partial = 0usize;
            for step in 0..16 {
                phase += if step % 5 == 4 { 4.2 } else { 0.012 };
                if step == 8 {
                    inc.set_pointer(0.28, 0.72, true);
                }
                let dirty = inc.render_bgra_dirty(&mut a, w, h, phase, true);
                let mut full_eng = SolarSystemEngine::new();
                full_eng.set_color(color, [0, 140, 255]);
                if step >= 8 {
                    full_eng.set_pointer(0.28, 0.72, true);
                }
                let mut want = vec![0u8; len];
                full_eng.render_bgra(&mut want, w, h, phase);
                assert!(a == want, "{color:?} step {step}: incremental != full at phase {phase}");
                if let LiveDirty::Rects(rects) = dirty {
                    partial += 1;
                    let strips = coalesce_present_strips(&rects, h, MAX_PRESENT_STRIPS);
                    assert!(strips.len() <= MAX_PRESENT_STRIPS);
                }
            }
            let min_partial = if color == LiveColor::HueShift { 6 } else { 10 };
            assert!(partial >= min_partial, "{color:?}: expected mostly partial frames, got {partial}");
        }

        // Verify pointer hysteresis ignores 1px jitter and HueShift skips unchanged hue steps for orbit tiles.
        let mut hs = SolarSystemEngine::new();
        hs.set_color(LiveColor::HueShift, [0, 140, 255]);
        hs.set_pointer(0.5, 0.5, true);
        let mut hs_buf = vec![0u8; (w * h * 4) as usize];
        assert_eq!(hs.render_bgra_dirty(&mut hs_buf, w, h, 3.0, true), LiveDirty::Full);
        let s0 = hs.pointer.sig();
        // Tiny sub-threshold jitter (0.5px on 4K width) leaves camera signature untouched.
        hs.set_pointer(0.5 + 0.5 / 3840.0, 0.5 + 0.5 / 2160.0, true);
        assert_eq!(hs.pointer.sig(), s0);
        // Same discrete hue_step (small phase step) keeps pure-orbit tiles out of dirty rects.
        if let LiveDirty::Rects(r_hs) = hs.render_bgra_dirty(&mut hs_buf, w, h, 3.005, true) {
            let pure_orbit_tile_dirtied = (0..(hs.tiles_x * hs.tiles_y)).any(|tid| {
                if hs.cur_orbit_dirty[tid] != 0 && hs.cur_dyn_dirty[tid] == 0 && hs.prev_dyn_dirty[tid] == 0 {
                    let tx = (tid % hs.tiles_x) as i32 * TILE as i32;
                    let ty = (tid / hs.tiles_x) as i32 * TILE as i32;
                    r_hs.iter().any(|rc| rc.x0 <= tx && rc.x1 > tx && rc.y0 <= ty && rc.y1 > ty)
                } else {
                    false
                }
            });
            assert!(
                !pure_orbit_tile_dirtied,
                "HueShift must not dirty pure-orbit tiles when hue_step is unchanged"
            );
        }

        // Verify all LiveColor themes produce distinct renders and pointer tilts camera cleanly.
        let frames: Vec<Vec<u8>> = LiveColor::ALL
            .iter()
            .map(|&c| {
                let mut e = SolarSystemEngine::new();
                e.set_color(c, [240, 60, 120]);
                let mut b = vec![0u8; len];
                e.render_bgra(&mut b, w, h, 5.2);
                b
            })
            .collect();
        for i in 0..frames.len() {
            for j in i + 1..frames.len() {
                assert!(frames[i] != frames[j], "theme {i} == theme {j}");
            }
        }
    }

    #[test]
    #[ignore]
    fn render_solar_system_preview_and_4k_bench() {
        let out_path = std::env::var("NFUA_SOLAR_PREVIEW_PATH")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("nfua-preview-solar_system_nasa_v5.png"));
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let (w1, h1, w4, h4) = (1920u32, 1080u32, 3840u32, 2160u32);
        let mut b1 = vec![0u8; (w1 * h1 * 4) as usize];
        let mut e1 = SolarSystemEngine::new();
        e1.render_bgra(&mut b1, w1, h1, 7.4);

        let f = std::fs::File::create(&out_path).unwrap();
        let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w1, h1);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let rgb: Vec<u8> = b1.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0]]).collect();
        enc.write_header().unwrap().write_image_data(&rgb).unwrap();

        let mut b4 = vec![0u8; (w4 * h4 * 4) as usize];
        let mut e4 = SolarSystemEngine::new();
        let _ = e4.render_bgra_dirty(&mut b4, w4, h4, 7.0, false);
        let time = |f: &mut dyn FnMut(f32)| {
            let mut best = f64::MAX;
            for i in 0..24 {
                let t = std::time::Instant::now();
                f(7.0 + i as f32 * 0.04);
                best = best.min(t.elapsed().as_secs_f64() * 1000.0);
            }
            best
        };
        let full_ms = time(&mut |p| {
            let _ = e4.render_bgra_dirty(&mut b4, w4, h4, p, false);
        });
        let mut dirty_cnt = 0usize;
        let mut inc_area = 0i64;
        let inc_ms = time(&mut |p| {
            if let LiveDirty::Rects(r) = e4.render_bgra_dirty(&mut b4, w4, h4, p, true) {
                dirty_cnt = r.len();
                inc_area = r.iter().map(|rc| i64::from(rc.x1 - rc.x0) * i64::from(rc.y1 - rc.y0)).sum();
            }
        });
        let dyn_tiles = e4.cur_dyn_dirty.iter().filter(|&&v| v != 0).count();
        let orb_tiles = e4.cur_orbit_dirty.iter().filter(|&&v| v != 0).count();
        eprintln!(
            "4K solar-system: full {full_ms:.2} ms | incremental {inc_ms:.2} ms | rects={dirty_cnt} area={:.1}% dyn_tiles={dyn_tiles}/{} orb_tiles={orb_tiles} | preview {}",
            inc_area as f64 * 100.0 / f64::from(w4 * h4),
            e4.tiles_x * e4.tiles_y,
            out_path.display()
        );
    }

    #[test]
    #[ignore]
    fn render_solar_orbits_comparison_4k() {
        let dir = std::env::var("NFUA_SOLAR_COMPARE_DIR")
            .unwrap_or_else(|_| "/tmp".to_string());
        let (w, h) = (3840u32, 2160u32);
        let mut buf = vec![0u8; (w * h * 4) as usize];
        for (label, show) in [("with_orbits", true), ("no_orbits", false)] {
            let mut eng = SolarSystemEngine::new();
            eng.set_show_orbits(show);
            eng.render_bgra(&mut buf, w, h, 7.4);
            let out_path = std::path::Path::new(&dir).join(format!("solar_{label}_4k.png"));
            let f = std::fs::File::create(&out_path).unwrap();
            let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w, h);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let rgb: Vec<u8> = buf
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| [p[2], p[1], p[0]])
                .collect();
            enc.write_header().unwrap().write_image_data(&rgb).unwrap();
            eprintln!("saved {}", out_path.display());
        }
    }

    #[test]
    fn solar_system_orbit_rotation_clamps_resets_and_wraps_seamlessly() {
        assert_eq!(HUE_STEP_DEG, 6.0);
        let (w, h) = (320u32, 180u32);
        let len = (w * h * 4) as usize;
        let mut eng = SolarSystemEngine::new();
        let mut b0 = vec![0u8; len];
        let mut b1 = vec![0u8; len];
        eng.render_bgra(&mut b0, w, h, 0.0);
        eng.render_bgra(&mut b1, w, h, 1000.0);
        let max_wrap_diff = b0.iter().zip(&b1).map(|(a, b)| (*a as i32 - *b as i32).abs()).max().unwrap();
        let mean_wrap_diff = b0
            .iter()
            .zip(&b1)
            .map(|(a, b)| (*a as i32 - *b as i32).abs() as f64)
            .sum::<f64>()
            / len as f64;
        assert!(
            max_wrap_diff <= 8 && mean_wrap_diff < 0.05,
            "solar-system wrap jump at phase=1000: max={max_wrap_diff}, mean={mean_wrap_diff:.4}"
        );

        // Interactive 3D camera rotation clamps pitch to [5°, 82°] and visibly rotates the frame.
        eng.adjust_orbit(0.85, 5.0);
        let (yaw, pitch_hi) = eng.user_orbit();
        assert!((yaw - 0.85).abs() < 1e-4);
        assert!((BASE_PITCH_DEG.to_radians() + pitch_hi - MAX_PITCH_DEG.to_radians()).abs() < 1e-4);
        let mut b_rot = vec![0u8; len];
        eng.render_bgra(&mut b_rot, w, h, 0.0);
        assert_ne!(b_rot, b0, "orbit rotation must change rendered 3D view");

        eng.adjust_orbit(0.0, -10.0);
        let (_, pitch_lo) = eng.user_orbit();
        assert!((BASE_PITCH_DEG.to_radians() + pitch_lo - MIN_PITCH_DEG.to_radians()).abs() < 1e-4);

        // Reset restores default camera bit-for-bit.
        eng.reset_orbit();
        assert_eq!(eng.user_orbit(), (0.0, 0.0));
        let mut b_reset = vec![0u8; len];
        eng.render_bgra(&mut b_reset, w, h, 0.0);
        assert_eq!(b_reset, b0, "reset_orbit restores exact default view");
    }

    #[test]
    fn fast_trig_and_uv_math_accuracy() {
        let mut max_u_err = 0.0f32;
        for i in 0..3600 {
            let ang = (i as f32 / 3600.0) * TAU - std::f32::consts::PI;
            let (s, c) = ang.sin_cos();
            let got = fast_lon_u(s, c);
            let want = s.atan2(c) * (1.0 / TAU) + 0.5;
            // Account for periodic wrap at u = 0 / 1 around x < 0, y == 0.
            let diff = ((got - want + 0.5).rem_euclid(1.0) - 0.5).abs();
            max_u_err = max_u_err.max(diff);
        }
        assert!(max_u_err < 3e-5, "fast_lon_u max error {max_u_err} exceeds 3e-5 turns");

        let mut max_v_err = 0.0f32;
        for i in 0..=2000 {
            let z = (i as f32 / 1000.0) - 1.0;
            let got = fast_lat_v(z);
            let want = 0.5 - z.clamp(-1.0, 1.0).asin() * (1.0 / std::f32::consts::PI);
            max_v_err = max_v_err.max((got - want).abs());
        }
        assert!(max_v_err < 3e-5, "fast_lat_v max error {max_v_err} exceeds 3e-5");

        let mut max_sin_err = 0.0f32;
        let mut max_cos_err = 0.0f32;
        for i in -2000..=2000 {
            let x = i as f32 * 0.025;
            max_sin_err = max_sin_err.max((fast_sin(x) - x.sin()).abs());
            max_cos_err = max_cos_err.max((fast_cos(x) - x.cos()).abs());
        }
        assert!(max_sin_err < 3e-4, "fast_sin max error {max_sin_err}");
        assert!(max_cos_err < 3e-4, "fast_cos max error {max_cos_err}");

        for v in [-123.7_f32, -1.0, -0.001, 0.0, 0.001, 1.0, 42.3, 3839.9] {
            assert_eq!(floor_i32(v), v.floor() as i32, "floor_i32({v})");
            assert_eq!(ceil_i32(v), v.ceil() as i32, "ceil_i32({v})");
        }
    }

    #[test]
    fn incremental_tile_sig_skips_unchanged_and_tracks_camera_orbit_with_zero_artifacts() {
        let (w, h) = (640u32, 360u32);
        let len = (w * h * 4) as usize;
        let dt = 0.25_f32 / 144.0_f32;

        let mut inc = SolarSystemEngine::new();
        let mut buf = vec![0u8; len];
        let mut want = vec![0u8; len];
        let mut phase = 7.4_f32;
        assert_eq!(inc.render_bgra_dirty(&mut buf, w, h, phase, true), LiveDirty::Full);

        let mut steady_dirty_px = 0i64;
        let mut steady_frames = 0i64;
        for step in 0..30 {
            phase += dt;
            if step == 18 {
                inc.adjust_orbit(0.32, 0.14);
            } else if step == 24 {
                inc.reset_orbit();
            }
            let dirty = inc.render_bgra_dirty(&mut buf, w, h, phase, true);
            let mut full = SolarSystemEngine::new();
            if (18..24).contains(&step) {
                full.adjust_orbit(0.32, 0.14);
            }
            full.render_bgra(&mut want, w, h, phase);
            assert!(buf == want, "step {step}: incremental output diverged from full render");

            if step < 18 {
                if let LiveDirty::Rects(rs) = dirty {
                    steady_dirty_px += rs
                        .iter()
                        .map(|r| i64::from(r.x1 - r.x0) * i64::from(r.y1 - r.y0))
                        .sum::<i64>();
                    steady_frames += 1;
                } else {
                    panic!("step {step}: expected incremental LiveDirty::Rects");
                }
            }
        }
        let avg_pct = (steady_dirty_px as f64 / steady_frames as f64) * 100.0 / f64::from(w * h);
        assert!(
            avg_pct < 15.0,
            "steady-state incremental dirty area should be tiny via tile_sig skipping, got {avg_pct:.1}%"
        );
    }
}
