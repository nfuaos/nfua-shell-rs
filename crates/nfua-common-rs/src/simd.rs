//! Runtime-dispatched SIMD span kernels for 32-bit BGRA software rendering.
//!
//! One universal binary: on `x86_64` CPUs with AVX2 (`x86-64-v3`, 2013+) the hot per-pixel
//! row loops run 8 pixels (32 bytes) per iteration; every other CPU (and every unaligned
//! tail pixel) uses the scalar reference. Both paths are **bit-for-bit identical** — the
//! unit tests below compare them directly.
//!
//! Detection runs once and is cached in an `AtomicU8`. `NFUA_NO_SIMD=1` forces the scalar
//! path (debugging / A-B comparisons).

use std::sync::atomic::{AtomicU8, Ordering};

const LEVEL_UNKNOWN: u8 = 0;
const LEVEL_SCALAR: u8 = 1;
const LEVEL_AVX2: u8 = 2;

static LEVEL: AtomicU8 = AtomicU8::new(LEVEL_UNKNOWN);

#[cold]
fn detect_level() -> u8 {
    let forced_off = std::env::var_os("NFUA_NO_SIMD").is_some_and(|v| !v.is_empty() && v != "0");
    #[cfg(target_arch = "x86_64")]
    let lvl = if !forced_off && std::arch::is_x86_feature_detected!("avx2") {
        LEVEL_AVX2
    } else {
        LEVEL_SCALAR
    };
    #[cfg(not(target_arch = "x86_64"))]
    let lvl = {
        let _ = forced_off;
        LEVEL_SCALAR
    };
    LEVEL.store(lvl, Ordering::Relaxed);
    lvl
}

/// `true` when the AVX2 kernels are active on this CPU (cached after the first call).
#[inline]
pub fn avx2_active() -> bool {
    let lvl = match LEVEL.load(Ordering::Relaxed) {
        LEVEL_UNKNOWN => detect_level(),
        l => l,
    };
    lvl == LEVEL_AVX2
}

/// Human-readable name of the active kernel set (`"avx2"` or `"scalar"`).
pub fn active_kernel_name() -> &'static str {
    if avx2_active() {
        "avx2"
    } else {
        "scalar"
    }
}

/// Exact `floor(x / 255)` for `x <= 65534`; scalar model of `avx2::div255_epu16`
/// (proved exhaustively over the blend range by the tests).
#[cfg(test)]
#[inline(always)]
fn div255(x: u32) -> u32 {
    (x + 1 + (x >> 8)) >> 8
}

// ---------------------------------------------------------------------------
// Public dispatchers
// ---------------------------------------------------------------------------

/// Fill every whole BGRA pixel of `dst` with `pat` (`[b, g, r, a]`).
#[inline]
pub fn fill_bgra(dst: &mut [u8], pat: [u8; 4]) {
    #[cfg(target_arch = "x86_64")]
    if avx2_active() && dst.len() >= 32 {
        // SAFETY: AVX2 support was verified at runtime.
        unsafe { avx2::fill_bgra(dst, pat) };
        return;
    }
    scalar::fill_bgra(dst, pat);
}

/// Blend constant `rgb` with 8-bit `alpha` over a BGRA span (alpha byte forced to 255):
/// `out = (src * a + dst * (255 - a) + 127) / 255` per channel.
#[inline]
pub fn blend_const_u8(dst: &mut [u8], rgb: (u8, u8, u8), alpha: u8) {
    #[cfg(target_arch = "x86_64")]
    if avx2_active() && dst.len() >= 32 {
        // SAFETY: AVX2 support was verified at runtime.
        unsafe { avx2::blend_const_u8(dst, rgb, alpha) };
        return;
    }
    scalar::blend_const_u8(dst, rgb, alpha);
}

/// Float blend of constant `rgb` over a BGRA span, identical to `modern_ui`'s per-pixel
/// `blend_px` for `0.001 < alpha < 0.999`: `round(dst * (1 - a) + src * a)`, alpha byte 255.
#[inline]
pub fn blend_const_f32(dst: &mut [u8], rgb: (u8, u8, u8), alpha: f32) {
    #[cfg(target_arch = "x86_64")]
    if avx2_active() && dst.len() >= 32 {
        // SAFETY: AVX2 support was verified at runtime.
        unsafe { avx2::blend_const_f32(dst, rgb, alpha) };
        return;
    }
    scalar::blend_const_f32(dst, rgb, alpha);
}

/// Composite a straight-alpha RGBA source row over a BGRA destination row of the same
/// pixel count: `a == 0` leaves the pixel untouched, otherwise
/// `out = (src * a + dst * (255 - a) + 127) / 255` with alpha byte 255.
#[inline]
pub fn blit_rgba_over_bgra(dst: &mut [u8], src_rgba: &[u8]) {
    #[cfg(target_arch = "x86_64")]
    if avx2_active() && dst.len() >= 32 && src_rgba.len() >= 32 {
        // SAFETY: AVX2 support was verified at runtime.
        unsafe { avx2::blit_rgba_over_bgra(dst, src_rgba) };
        return;
    }
    scalar::blit_rgba_over_bgra(dst, src_rgba);
}

/// Darken a BGRA span: `c = c * keep / 255` (floor) per channel, alpha byte 255.
/// `keep > 255` keeps the historical `as u8` wrap-around and always uses the scalar path.
#[inline]
pub fn dim_bgra(dst: &mut [u8], keep: u32) {
    #[cfg(target_arch = "x86_64")]
    if keep <= 255 && avx2_active() && dst.len() >= 32 {
        // SAFETY: AVX2 support was verified at runtime.
        unsafe { avx2::dim_bgra(dst, keep as u8) };
        return;
    }
    scalar::dim_bgra(dst, keep);
}

// ---------------------------------------------------------------------------
// Scalar reference kernels (also used for tails)
// ---------------------------------------------------------------------------

pub mod scalar {
    pub fn fill_bgra(dst: &mut [u8], pat: [u8; 4]) {
        for px in dst.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&pat);
        }
    }

    pub fn blend_const_u8(dst: &mut [u8], rgb: (u8, u8, u8), alpha: u8) {
        let au = alpha as u32;
        let inv = 255 - au;
        let sb = rgb.2 as u32 * au;
        let sg = rgb.1 as u32 * au;
        let sr = rgb.0 as u32 * au;
        for px in dst.as_chunks_mut::<4>().0 {
            px[0] = ((sb + px[0] as u32 * inv + 127) / 255) as u8;
            px[1] = ((sg + px[1] as u32 * inv + 127) / 255) as u8;
            px[2] = ((sr + px[2] as u32 * inv + 127) / 255) as u8;
            px[3] = 255;
        }
    }

    pub fn blend_const_f32(dst: &mut [u8], rgb: (u8, u8, u8), alpha: f32) {
        let inv = 1.0 - alpha;
        let cb = rgb.2 as f32 * alpha;
        let cg = rgb.1 as f32 * alpha;
        let cr = rgb.0 as f32 * alpha;
        for px in dst.as_chunks_mut::<4>().0 {
            px[0] = ((px[0] as f32) * inv + cb).round().clamp(0.0, 255.0) as u8;
            px[1] = ((px[1] as f32) * inv + cg).round().clamp(0.0, 255.0) as u8;
            px[2] = ((px[2] as f32) * inv + cr).round().clamp(0.0, 255.0) as u8;
            px[3] = 255;
        }
    }

    pub fn blit_rgba_over_bgra(dst: &mut [u8], src_rgba: &[u8]) {
        for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src_rgba.as_chunks::<4>().0.iter()) {
            let a = s[3] as u32;
            if a == 0 {
                continue;
            }
            if a == 255 {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 255;
            } else {
                let inv = 255 - a;
                d[0] = ((s[2] as u32 * a + d[0] as u32 * inv + 127) / 255) as u8;
                d[1] = ((s[1] as u32 * a + d[1] as u32 * inv + 127) / 255) as u8;
                d[2] = ((s[0] as u32 * a + d[2] as u32 * inv + 127) / 255) as u8;
                d[3] = 255;
            }
        }
    }

    pub fn dim_bgra(dst: &mut [u8], keep: u32) {
        for px in dst.as_chunks_mut::<4>().0 {
            px[0] = ((px[0] as u32 * keep) / 255) as u8;
            px[1] = ((px[1] as u32 * keep) / 255) as u8;
            px[2] = ((px[2] as u32 * keep) / 255) as u8;
            px[3] = 255;
        }
    }
}

// ---------------------------------------------------------------------------
// AVX2 kernels (x86-64-v3)
// ---------------------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
pub mod avx2 {
    use super::scalar;
    use std::arch::x86_64::*;

    /// Exact `floor(x / 255)` on u16 lanes holding `x <= 65152`.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn div255_epu16(x: __m256i) -> __m256i {
        let one = _mm256_set1_epi16(1);
        _mm256_srli_epi16::<8>(_mm256_add_epi16(_mm256_add_epi16(x, one), _mm256_srli_epi16::<8>(x)))
    }

    /// Opaque-alpha mask (`0xFF` in byte 3 of every pixel).
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn alpha_mask() -> __m256i {
        _mm256_set1_epi32(0xFF00_0000u32 as i32)
    }

    /// # Safety
    /// Caller must ensure the CPU supports AVX2.
    #[target_feature(enable = "avx2")]
    pub unsafe fn fill_bgra(dst: &mut [u8], pat: [u8; 4]) {
        let v = _mm256_set1_epi32(i32::from_le_bytes(pat));
        let n = dst.len() / 4;
        let blocks = n / 8;
        let p = dst.as_mut_ptr();
        let mut i = 0usize;
        // Unroll x4 (128 bytes) for large spans.
        while i + 4 <= blocks {
            let q = p.add(i * 32) as *mut __m256i;
            _mm256_storeu_si256(q, v);
            _mm256_storeu_si256(q.add(1), v);
            _mm256_storeu_si256(q.add(2), v);
            _mm256_storeu_si256(q.add(3), v);
            i += 4;
        }
        while i < blocks {
            _mm256_storeu_si256(p.add(i * 32) as *mut __m256i, v);
            i += 1;
        }
        scalar::fill_bgra(&mut dst[blocks * 32..n * 4], pat);
    }

    /// # Safety
    /// Caller must ensure the CPU supports AVX2.
    #[target_feature(enable = "avx2")]
    pub unsafe fn blend_const_u8(dst: &mut [u8], rgb: (u8, u8, u8), alpha: u8) {
        let a = alpha as u16;
        let inv = 255 - a;
        // Per 16-bit lane pattern [b, g, r, a] x 4 pixels: src*a + 127, and dst multiplier.
        let sb = (rgb.2 as u16 * a + 127) as i16;
        let sg = (rgb.1 as u16 * a + 127) as i16;
        let sr = (rgb.0 as u16 * a + 127) as i16;
        let src_term = _mm256_setr_epi16(
            sb, sg, sr, 0, sb, sg, sr, 0, sb, sg, sr, 0, sb, sg, sr, 0,
        );
        let mul = _mm256_set1_epi16(inv as i16);
        let zero = _mm256_setzero_si256();
        let amask = alpha_mask();
        let n = dst.len() / 4;
        let blocks = n / 8;
        let p = dst.as_mut_ptr();
        for i in 0..blocks {
            let q = p.add(i * 32) as *mut __m256i;
            let d = _mm256_loadu_si256(q);
            let lo = _mm256_unpacklo_epi8(d, zero);
            let hi = _mm256_unpackhi_epi8(d, zero);
            let lo = div255_epu16(_mm256_add_epi16(_mm256_mullo_epi16(lo, mul), src_term));
            let hi = div255_epu16(_mm256_add_epi16(_mm256_mullo_epi16(hi, mul), src_term));
            let out = _mm256_or_si256(_mm256_packus_epi16(lo, hi), amask);
            _mm256_storeu_si256(q, out);
        }
        scalar::blend_const_u8(&mut dst[blocks * 32..n * 4], rgb, alpha);
    }

    /// Exact `f32::round` (half away from zero) for non-negative finite lanes.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn round_half_away_nonneg(x: __m256) -> __m256 {
        let t = _mm256_round_ps::<{ _MM_FROUND_TO_ZERO | _MM_FROUND_NO_EXC }>(x);
        // `x - trunc(x)` is exact (Sterbenz), so the >= 0.5 test is exact too.
        let frac = _mm256_sub_ps(x, t);
        let up = _mm256_cmp_ps::<_CMP_GE_OQ>(frac, _mm256_set1_ps(0.5));
        _mm256_add_ps(t, _mm256_and_ps(up, _mm256_set1_ps(1.0)))
    }

    /// # Safety
    /// Caller must ensure the CPU supports AVX2.
    #[target_feature(enable = "avx2")]
    pub unsafe fn blend_const_f32(dst: &mut [u8], rgb: (u8, u8, u8), alpha: f32) {
        let inv = _mm256_set1_ps(1.0 - alpha);
        let cb = rgb.2 as f32 * alpha;
        let cg = rgb.1 as f32 * alpha;
        let cr = rgb.0 as f32 * alpha;
        // Two pixels per f32 vector: [b, g, r, a, b, g, r, a].
        let cterm = _mm256_setr_ps(cb, cg, cr, 0.0, cb, cg, cr, 0.0);
        let lo_clamp = _mm256_setzero_ps();
        let hi_clamp = _mm256_set1_ps(255.0);
        let fix_order = _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7);
        let amask = alpha_mask();
        let n = dst.len() / 4;
        let blocks = n / 8;
        let p = dst.as_mut_ptr();
        for i in 0..blocks {
            let base = p.add(i * 32);
            let mut ints = [_mm256_setzero_si256(); 4];
            for (k, slot) in ints.iter_mut().enumerate() {
                let bytes = _mm_loadl_epi64(base.add(k * 8) as *const __m128i);
                let f = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(bytes));
                // Separate mul + add (no FMA) to match the scalar rounding exactly.
                let v = _mm256_add_ps(_mm256_mul_ps(f, inv), cterm);
                let v = round_half_away_nonneg(v);
                let v = _mm256_min_ps(_mm256_max_ps(v, lo_clamp), hi_clamp);
                *slot = _mm256_cvttps_epi32(v);
            }
            let ab = _mm256_packus_epi32(ints[0], ints[1]);
            let cd = _mm256_packus_epi32(ints[2], ints[3]);
            let bytes = _mm256_packus_epi16(ab, cd);
            let bytes = _mm256_permutevar8x32_epi32(bytes, fix_order);
            _mm256_storeu_si256(base as *mut __m256i, _mm256_or_si256(bytes, amask));
        }
        scalar::blend_const_f32(&mut dst[blocks * 32..n * 4], rgb, alpha);
    }

    /// # Safety
    /// Caller must ensure the CPU supports AVX2.
    #[target_feature(enable = "avx2")]
    pub unsafe fn blit_rgba_over_bgra(dst: &mut [u8], src_rgba: &[u8]) {
        let n = (dst.len() / 4).min(src_rgba.len() / 4);
        let blocks = n / 8;
        let swap_rb = _mm256_setr_epi8(
            2, 1, 0, 3, 6, 5, 4, 7, 10, 9, 8, 11, 14, 13, 12, 15, //
            2, 1, 0, 3, 6, 5, 4, 7, 10, 9, 8, 11, 14, 13, 12, 15,
        );
        let bcast_a = _mm256_setr_epi8(
            3, 3, 3, 3, 7, 7, 7, 7, 11, 11, 11, 11, 15, 15, 15, 15, //
            3, 3, 3, 3, 7, 7, 7, 7, 11, 11, 11, 11, 15, 15, 15, 15,
        );
        let zero = _mm256_setzero_si256();
        let ones = _mm256_set1_epi8(-1);
        let bias = _mm256_set1_epi16(127);
        let amask = alpha_mask();
        let dp = dst.as_mut_ptr();
        let sp = src_rgba.as_ptr();
        for i in 0..blocks {
            let s = _mm256_loadu_si256(sp.add(i * 32) as *const __m256i);
            let a_only = _mm256_and_si256(s, amask);
            if _mm256_testz_si256(a_only, a_only) != 0 {
                continue; // all 8 pixels fully transparent
            }
            let q = dp.add(i * 32) as *mut __m256i;
            let sbgra = _mm256_shuffle_epi8(s, swap_rb);
            if _mm256_testc_si256(a_only, amask) != 0 {
                // All 8 opaque: straight copy.
                _mm256_storeu_si256(q, _mm256_or_si256(sbgra, amask));
                continue;
            }
            let d = _mm256_loadu_si256(q);
            let a = _mm256_shuffle_epi8(s, bcast_a);
            let inv = _mm256_xor_si256(a, ones); // 255 - a
            let mix = |sv: __m256i, dv: __m256i, av: __m256i, iv: __m256i| -> __m256i {
                let x = _mm256_add_epi16(
                    _mm256_add_epi16(_mm256_mullo_epi16(sv, av), _mm256_mullo_epi16(dv, iv)),
                    bias,
                );
                div255_epu16(x)
            };
            let lo = mix(
                _mm256_unpacklo_epi8(sbgra, zero),
                _mm256_unpacklo_epi8(d, zero),
                _mm256_unpacklo_epi8(a, zero),
                _mm256_unpacklo_epi8(inv, zero),
            );
            let hi = mix(
                _mm256_unpackhi_epi8(sbgra, zero),
                _mm256_unpackhi_epi8(d, zero),
                _mm256_unpackhi_epi8(a, zero),
                _mm256_unpackhi_epi8(inv, zero),
            );
            let out = _mm256_or_si256(_mm256_packus_epi16(lo, hi), amask);
            // Transparent pixels keep the destination untouched (including its alpha byte).
            let transparent = _mm256_cmpeq_epi32(a_only, zero);
            _mm256_storeu_si256(q, _mm256_blendv_epi8(out, d, transparent));
        }
        scalar::blit_rgba_over_bgra(&mut dst[blocks * 32..n * 4], &src_rgba[blocks * 32..n * 4]);
    }

    /// # Safety
    /// Caller must ensure the CPU supports AVX2.
    #[target_feature(enable = "avx2")]
    pub unsafe fn dim_bgra(dst: &mut [u8], keep: u8) {
        let mul = _mm256_set1_epi16(keep as i16);
        let zero = _mm256_setzero_si256();
        let amask = alpha_mask();
        let n = dst.len() / 4;
        let blocks = n / 8;
        let p = dst.as_mut_ptr();
        for i in 0..blocks {
            let q = p.add(i * 32) as *mut __m256i;
            let d = _mm256_loadu_si256(q);
            let lo = div255_epu16(_mm256_mullo_epi16(_mm256_unpacklo_epi8(d, zero), mul));
            let hi = div255_epu16(_mm256_mullo_epi16(_mm256_unpackhi_epi8(d, zero), mul));
            _mm256_storeu_si256(q, _mm256_or_si256(_mm256_packus_epi16(lo, hi), amask));
        }
        scalar::dim_bgra(&mut dst[blocks * 32..n * 4], keep as u32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDTHS: [usize; 13] = [0, 1, 3, 7, 8, 9, 15, 16, 17, 31, 32, 33, 100];
    const ALPHAS: [u8; 7] = [0, 1, 64, 127, 128, 254, 255];
    const OFFSETS: [usize; 4] = [0, 1, 3, 5];

    fn noise(len: usize, seed: u32) -> Vec<u8> {
        let mut s = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
        (0..len)
            .map(|i| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                // Sprinkle exact edge values 0x00 / 0xFF.
                match i % 11 {
                    0 => 0x00,
                    1 => 0xFF,
                    _ => (s >> 7) as u8,
                }
            })
            .collect()
    }

    fn colors() -> Vec<(u8, u8, u8)> {
        vec![(0, 0, 0), (255, 255, 255), (0xFF, 0x00, 0x7F), (0x38, 0xBD, 0xF8), (1, 254, 128)]
    }

    #[test]
    fn div255_formula_is_exact_over_blend_range() {
        for x in 0..=65152u32 {
            assert_eq!(div255(x), x / 255, "x={x}");
        }
    }

    #[test]
    fn dispatch_reports_kernel() {
        let name = active_kernel_name();
        assert!(name == "avx2" || name == "scalar");
        eprintln!("nfua simd kernel: {name}");
    }

    #[cfg(target_arch = "x86_64")]
    fn has_avx2() -> bool {
        if std::arch::is_x86_feature_detected!("avx2") {
            true
        } else {
            eprintln!("AVX2 not available on this CPU: parity tests skipped");
            false
        }
    }

    /// Run `f_scalar` and `f_avx2` on identical copies of every (offset, width) slice of a
    /// noisy row and assert the whole buffer (including guard bytes) matches.
    #[cfg(target_arch = "x86_64")]
    fn parity(label: &str, f_scalar: &dyn Fn(&mut [u8]), f_avx2: &dyn Fn(&mut [u8])) {
        for (seed, &w) in WIDTHS.iter().enumerate() {
            for &off in &OFFSETS {
                let base = noise((w + off + 4) * 4 + 3, seed as u32 * 31 + off as u32);
                // Odd byte offset too (unaligned pointer), not just unaligned pixel X.
                for byte_shift in [0usize, 1] {
                    let mut a = base.clone();
                    let mut b = base.clone();
                    let start = off * 4 + byte_shift;
                    f_scalar(&mut a[start..start + w * 4]);
                    f_avx2(&mut b[start..start + w * 4]);
                    assert_eq!(a, b, "{label}: width={w} offset={off} shift={byte_shift}");
                }
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn avx2_fill_matches_scalar() {
        if !has_avx2() {
            return;
        }
        for pat in [[0u8, 0, 0, 255], [255, 255, 255, 255], [0x12, 0x34, 0x56, 0x78]] {
            parity(
                "fill",
                &|d| scalar::fill_bgra(d, pat),
                &|d| unsafe { avx2::fill_bgra(d, pat) },
            );
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn avx2_blend_const_u8_matches_scalar() {
        if !has_avx2() {
            return;
        }
        for rgb in colors() {
            for a in ALPHAS {
                parity(
                    &format!("blend_u8 rgb={rgb:?} a={a}"),
                    &|d| scalar::blend_const_u8(d, rgb, a),
                    &|d| unsafe { avx2::blend_const_u8(d, rgb, a) },
                );
            }
        }
        // Exhaustive: every destination byte x every alpha for the edge colors.
        let row: Vec<u8> = (0..=255u8).flat_map(|v| [v, v, v, v]).collect();
        for rgb in [(0, 0, 0), (255, 255, 255), (0, 128, 255)] {
            for a in 0..=255u8 {
                let mut s = row.clone();
                let mut v = row.clone();
                scalar::blend_const_u8(&mut s, rgb, a);
                unsafe { avx2::blend_const_u8(&mut v, rgb, a) };
                assert_eq!(s, v, "exhaustive blend_u8 rgb={rgb:?} a={a}");
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn avx2_blend_const_f32_matches_scalar() {
        if !has_avx2() {
            return;
        }
        let mut alphas: Vec<f32> = ALPHAS.iter().map(|&a| a as f32 / 255.0).collect();
        alphas.extend([0.0011, 0.5, 0.6, 0.25, 0.998_9, 1.0 / 3.0, 0.7]);
        for rgb in colors() {
            for &a in &alphas {
                parity(
                    &format!("blend_f32 rgb={rgb:?} a={a}"),
                    &|d| scalar::blend_const_f32(d, rgb, a),
                    &|d| unsafe { avx2::blend_const_f32(d, rgb, a) },
                );
            }
        }
        // Dense alpha sweep across every destination byte (hits exact .5 rounding ties).
        let row: Vec<u8> = (0..=255u8).flat_map(|v| [v, 255 - v, v / 2, v]).collect();
        for step in 1..1000 {
            let a = step as f32 / 1000.0;
            for rgb in [(0, 0, 0), (255, 255, 255), (1, 127, 254)] {
                let mut s = row.clone();
                let mut v = row.clone();
                scalar::blend_const_f32(&mut s, rgb, a);
                unsafe { avx2::blend_const_f32(&mut v, rgb, a) };
                assert_eq!(s, v, "sweep blend_f32 rgb={rgb:?} a={a}");
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn avx2_blit_rgba_matches_scalar() {
        if !has_avx2() {
            return;
        }
        for (k, &w) in WIDTHS.iter().enumerate() {
            for &off in &OFFSETS {
                // Source alphas cycle through the edge list plus random values; also
                // all-opaque and all-transparent rows to exercise the block fast paths.
                let mut srcs = vec![noise(w * 4, 900 + k as u32)];
                let mut cyc = noise(w * 4, 77 + k as u32);
                for (i, px) in cyc.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    px[3] = ALPHAS[i % ALPHAS.len()];
                }
                srcs.push(cyc);
                for fixed in ALPHAS {
                    let mut s = noise(w * 4, 5 + fixed as u32);
                    for px in s.as_chunks_mut::<4>().0 {
                        px[3] = fixed;
                    }
                    srcs.push(s);
                }
                for src in &srcs {
                    let base = noise((w + off + 2) * 4, 3 + k as u32);
                    let mut a = base.clone();
                    let mut b = base.clone();
                    let r = off * 4..off * 4 + w * 4;
                    scalar::blit_rgba_over_bgra(&mut a[r.clone()], src);
                    unsafe { avx2::blit_rgba_over_bgra(&mut b[r], src) };
                    assert_eq!(a, b, "blit width={w} offset={off}");
                }
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn avx2_dim_matches_scalar() {
        if !has_avx2() {
            return;
        }
        for keep in [0u8, 1, 64, 127, 128, 200, 254, 255] {
            parity(
                &format!("dim keep={keep}"),
                &|d| scalar::dim_bgra(d, keep as u32),
                &|d| unsafe { avx2::dim_bgra(d, keep) },
            );
        }
    }

    /// Scalar vs AVX2 throughput on a full 4K (3840x2160) BGRA buffer.
    /// Run with `--nocapture` to see the numbers (release mode for real figures).
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn bench_4k_scalar_vs_avx2() {
        use std::hint::black_box;
        use std::time::Instant;
        if !has_avx2() {
            return;
        }
        const W: usize = 3840;
        const H: usize = 2160;
        let mut buf = noise(W * H * 4, 42);
        let icon = noise(W * H * 4, 43);
        let iters = 3;
        let time = |buf: &mut Vec<u8>, f: &dyn Fn(&mut [u8])| -> f64 {
            f(buf); // warm-up
            let t = Instant::now();
            for _ in 0..iters {
                f(black_box(buf.as_mut_slice()));
            }
            t.elapsed().as_secs_f64() * 1000.0 / iters as f64
        };
        type K<'a> = (&'a str, Box<dyn Fn(&mut [u8]) + 'a>, Box<dyn Fn(&mut [u8]) + 'a>);
        let kernels: Vec<K> = vec![
            (
                "fill (clear)",
                Box::new(|d| scalar::fill_bgra(d, [1, 2, 3, 255])),
                Box::new(|d| unsafe { avx2::fill_bgra(d, [1, 2, 3, 255]) }),
            ),
            (
                "blend u8 a=128",
                Box::new(|d| scalar::blend_const_u8(d, (10, 20, 30), 128)),
                Box::new(|d| unsafe { avx2::blend_const_u8(d, (10, 20, 30), 128) }),
            ),
            (
                "blend f32 a=0.6",
                Box::new(|d| scalar::blend_const_f32(d, (10, 20, 30), 0.6)),
                Box::new(|d| unsafe { avx2::blend_const_f32(d, (10, 20, 30), 0.6) }),
            ),
            (
                "blit rgba (mixed alpha)",
                Box::new(|d| scalar::blit_rgba_over_bgra(d, &icon)),
                Box::new(|d| unsafe { avx2::blit_rgba_over_bgra(d, &icon) }),
            ),
            (
                "dim keep=160",
                Box::new(|d| scalar::dim_bgra(d, 160)),
                Box::new(|d| unsafe { avx2::dim_bgra(d, 160) }),
            ),
        ];
        eprintln!("4K 3840x2160 BGRA, mean of {iters} runs:");
        for (name, s, v) in &kernels {
            let ts = time(&mut buf, s.as_ref());
            let tv = time(&mut buf, v.as_ref());
            eprintln!("  {name:<24} scalar {ts:8.2} ms   avx2 {tv:8.2} ms   x{:.1}", ts / tv);
        }
    }

    // ----- End-to-end: rewired public drawing APIs vs their original per-pixel loops -----

    fn noisy_surface(w: u32, h: u32, seed: u32) -> crate::shm_surface::ShmSurface {
        let mut surf = crate::shm_surface::ShmSurface::new_offscreen(w, h);
        let n = noise((w * h * 4) as usize, seed);
        surf.pixels_mut().copy_from_slice(&n);
        surf
    }

    fn rects() -> Vec<(i32, i32, i32, i32)> {
        let mut v = vec![(-5, -5, 300, 300), (0, 0, 0, 5), (3, 2, 1, 1), (120, 60, 50, 9)];
        for (k, &w) in WIDTHS.iter().enumerate() {
            v.push((k as i32 * 3 - 4, k as i32, w as i32, 3));
        }
        v
    }

    #[test]
    fn surface_fill_blend_dim_match_original_loops() {
        for (x, y, w, h) in rects() {
            for rgb in colors() {
                let mut fast = noisy_surface(131, 67, 9);
                let mut refr = noisy_surface(131, 67, 9);
                fast.fill_rect(x, y, w, h, rgb);
                ref_rect(&mut refr, x, y, w, h, |p| {
                    p.copy_from_slice(&[rgb.2, rgb.1, rgb.0, 255]);
                });
                assert_eq!(fast.pixels(), refr.pixels(), "fill_rect {x},{y},{w},{h}");
                for a in ALPHAS {
                    let mut fast = noisy_surface(131, 67, 11);
                    let mut refr = noisy_surface(131, 67, 11);
                    fast.blend_rect(x, y, w, h, rgb, a);
                    if a == 255 {
                        refr.fill_rect(x, y, w, h, rgb);
                    } else if a > 0 {
                        let (au, inv) = (a as u32, 255 - a as u32);
                        ref_rect(&mut refr, x, y, w, h, |p| {
                            p[0] = ((rgb.2 as u32 * au + p[0] as u32 * inv + 127) / 255) as u8;
                            p[1] = ((rgb.1 as u32 * au + p[1] as u32 * inv + 127) / 255) as u8;
                            p[2] = ((rgb.0 as u32 * au + p[2] as u32 * inv + 127) / 255) as u8;
                            p[3] = 255;
                        });
                    }
                    assert_eq!(fast.pixels(), refr.pixels(), "blend_rect {x},{y},{w},{h} a={a}");
                }
            }
        }
        for keep in [0u32, 1, 128, 255, 300] {
            let mut fast = noisy_surface(37, 5, 13);
            let mut refr = noisy_surface(37, 5, 13);
            fast.dim_all(keep);
            for p in refr.pixels_mut().as_chunks_mut::<4>().0 {
                for c in &mut p[..3] {
                    *c = ((*c as u32 * keep) / 255) as u8;
                }
                p[3] = 255;
            }
            assert_eq!(fast.pixels(), refr.pixels(), "dim_all keep={keep}");
        }
        let mut fast = noisy_surface(33, 3, 17);
        fast.clear((0x38, 0xBD, 0xF8));
        assert!(fast.pixels().as_chunks::<4>().0.iter().all(|p| p == &[0xF8, 0xBD, 0x38, 255]));
    }

    fn ref_rect(
        surf: &mut crate::shm_surface::ShmSurface,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        f: impl Fn(&mut [u8]),
    ) {
        let (bw, bh) = (surf.width() as i32, surf.height() as i32);
        let buf = surf.pixels_mut();
        for py in y.max(0)..(y + h).min(bh) {
            for px in x.max(0)..(x + w).min(bw) {
                let o = ((py * bw + px) * 4) as usize;
                f(&mut buf[o..o + 4]);
            }
        }
    }

    #[test]
    fn icon_blit_matches_original_loop_with_clipping() {
        use crate::icon_loader::{blit_rgba_to_bgra, IconPixmap};
        let (bw, bh) = (61u32, 23u32);
        for (k, iw) in [1u32, 7, 8, 9, 17, 33, 40].into_iter().enumerate() {
            let mut rgba = noise((iw * 9 * 4) as usize, 50 + k as u32);
            for (i, px) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                if i % 5 == 0 {
                    px[3] = ALPHAS[i % ALPHAS.len()];
                }
            }
            let icon = IconPixmap { w: iw, h: 9, rgba };
            for (dx, dy) in [(0, 0), (-3, -2), (50, 18), (-40, 5), (61, 0), (13, 7)] {
                // Also a destination slice that ends mid-row (partial last row).
                for cut in [0usize, 37] {
                    let base = noise((bw * bh * 4) as usize - cut, 60 + k as u32);
                    let mut fast = base.clone();
                    let mut refr = base.clone();
                    blit_rgba_to_bgra(&mut fast, bw, bh, dx, dy, &icon);
                    ref_blit(&mut refr, bw, bh, dx, dy, &icon);
                    assert_eq!(fast, refr, "icon w={iw} at ({dx},{dy}) cut={cut}");
                }
            }
        }
    }

    fn ref_blit(dst: &mut [u8], dst_w: u32, dst_h: u32, dx: i32, dy: i32, icon: &crate::icon_loader::IconPixmap) {
        for sy in 0..icon.h as i32 {
            let py = dy + sy;
            if py < 0 || py >= dst_h as i32 {
                continue;
            }
            for sx in 0..icon.w as i32 {
                let px = dx + sx;
                if px < 0 || px >= dst_w as i32 {
                    continue;
                }
                let si = ((sy as u32 * icon.w + sx as u32) * 4) as usize;
                let a = icon.rgba[si + 3] as u32;
                let di = ((py as u32 * dst_w + px as u32) * 4) as usize;
                if a == 0 || di + 3 >= dst.len() {
                    continue;
                }
                let (r, g, b) = (icon.rgba[si] as u32, icon.rgba[si + 1] as u32, icon.rgba[si + 2] as u32);
                let inv = 255 - a;
                dst[di] = ((b * a + dst[di] as u32 * inv + 127) / 255) as u8;
                dst[di + 1] = ((g * a + dst[di + 1] as u32 * inv + 127) / 255) as u8;
                dst[di + 2] = ((r * a + dst[di + 2] as u32 * inv + 127) / 255) as u8;
                dst[di + 3] = 255;
            }
        }
    }
}
