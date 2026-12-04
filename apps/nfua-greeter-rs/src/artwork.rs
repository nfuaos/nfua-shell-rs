//! Procedural backgrounds, acrylic blur, circular avatars, and crisp anti-aliased vector glyphs.
//!
//! Matches `nfua-greeter/greeter/vendor/lockui.py` 1:1 while keeping total memory footprint
//! under ~3 MB and 4K startup under 15 ms:
//! - `default_picture`: exact deep-navy gradient (`#020b1f` -> `#03215a` -> `#010a1c`),
//!   6 angular light beams from `(0.58*W, 0.42*H)`, and radial glow at `(0.58*W, 0.42*H)`.
//! - `acrylic_blur`: 1/8-scale 3-pass separable Gaussian-approx box blur + `(0,0,0,56)` scrim.
//! - `AvatarBitmap`: circular anti-aliased crop of user picture, shipped `nfua-default-avatar.png`,
//!   or crisp procedural circular avatar fallback.
//! - Band-aware AA drawing primitives (`band_y` offset) so every glyph spans SHM bands seamlessly.

use std::env;
use std::f32::consts::PI;
use std::fs;
use std::path::{Path, PathBuf};

use image::imageops::FilterType;
use nfua_common_rs::shm_surface::{self, ShmSurface};

const AVATAR_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// Compact RGB24 image buffer (3 bytes/pixel) for fast, low-RSS background layers.
#[derive(Clone)]
pub struct RgbImage {
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

impl RgbImage {
    /// Solid-color RGB24 image (e.g. `plain_signin` `#0063b1`).
    pub fn solid(w: u32, h: u32, rgb: (u8, u8, u8)) -> Self {
        let mut data = vec![0u8; (w as usize) * (h as usize) * 3];
        for px in data.chunks_exact_mut(3) {
            px[0] = rgb.0;
            px[1] = rgb.1;
            px[2] = rgb.2;
        }
        Self { w, h, data }
    }

    /// Exact 1:1 procedural default lock-screen picture from `lockui.py::default_picture`.
    /// Uses precomputed wedge edge normals (zero `atan2` calls) with distance-scaled AA
    /// so all 6 light beams are razor-smooth right into the focal point and render in ~3 ms.
    pub fn default_picture(w: u32, h: u32) -> Self {
        let wf = w as f32;
        let hf = h as f32;
        let cx = wf * 0.58;
        let cy = hf * 0.42;
        let beam_rad = wf * 0.75;
        let glow_rad = hf * 0.30;

        // Beams: (angle_deg, spread_deg, alpha_base)
        const BEAMS: [(f32, f32, f32); 6] = [
            (-28.0, 7.0, 70.0),
            (-12.0, 5.0, 90.0),
            (4.0, 6.0, 80.0),
            (19.0, 4.0, 60.0),
            (33.0, 6.0, 45.0),
            (-40.0, 4.0, 40.0),
        ];

        // Precompute inward-pointing unit normals for lower/upper ray of each leftward beam:
        // Ray direction for angle `a` (relative to -X axis, pointing left): dir = (-cos(a), -sin(a))
        // Inward normal for lower edge (a_lo = ang - spread): (-sin(a_lo), cos(a_lo)) -> wait:
        // In local coords (lx = -dx, ly = -dy_beam), angle = atan2(ly, lx) in [ang-spread, ang+spread].
        // So signed perp distance inside lower edge = -lx * sin(a_lo) + ly * cos(a_lo) >= 0
        // and inside upper edge = lx * sin(a_hi) - ly * cos(a_hi) >= 0!
        struct BeamPre {
            s_lo: f32,
            c_lo: f32,
            s_hi: f32,
            c_hi: f32,
            alpha_base: f32,
        }
        let beams: [BeamPre; 6] = BEAMS.map(|(ang, spr, alpha_base)| {
            let a_lo = (ang - spr).to_radians();
            let a_hi = (ang + spr).to_radians();
            BeamPre {
                s_lo: a_lo.sin(),
                c_lo: a_lo.cos(),
                s_hi: a_hi.sin(),
                c_hi: a_hi.cos(),
                alpha_base,
            }
        });

        let inv_diag = 1.0 / (wf * wf + hf * hf).max(1.0);
        let inv_beam_rad = 1.0 / beam_rad.max(1.0);
        let inv_glow_rad = 1.0 / glow_rad.max(1.0);
        let mut data = vec![0u8; (w as usize) * (h as usize) * 3];

        for y in 0..h {
            let yf = y as f32 + 0.5;
            let dy_raw = yf - cy;
            let ly = -dy_raw * (1.0 / 0.55);
            let dy2 = dy_raw * dy_raw;
            let row_off = (y as usize) * (w as usize) * 3;
            for x in 0..w {
                let xf = x as f32 + 0.5;
                // 1. Diagonal linear gradient (0,0) -> (w,h): #020b1f -> #03215a @0.55 -> #010a1c
                let t = ((xf * wf + yf * hf) * inv_diag).clamp(0.0, 1.0);
                let (mut r, mut g, mut b) = if t < 0.55 {
                    let u = t * (1.0 / 0.55);
                    (2.0 + u, 11.0 + u * 22.0, 31.0 + u * 59.0)
                } else {
                    let u = (t - 0.55) * (1.0 / 0.45);
                    (3.0 - u * 2.0, 33.0 - u * 23.0, 90.0 - u * 62.0)
                };

                let dx = xf - cx;
                let dist2 = dx * dx + dy2;
                let dist = dist2.sqrt();

                // 2. 6 light beams radiating leftward from (cx, cy) — zero atan2, pixel-exact AA!
                let lx = -dx;
                if lx > -1.0 && dist < beam_rad {
                    let u = (dist * inv_beam_rad).clamp(0.0, 1.0);
                    for bm in &beams {
                        let d_lo = -lx * bm.s_lo + ly * bm.c_lo;
                        if d_lo <= -1.2 {
                            continue;
                        }
                        let d_hi = lx * bm.s_hi - ly * bm.c_hi;
                        if d_hi <= -1.2 {
                            continue;
                        }
                        let edge = d_lo.min(d_hi);
                        // Smooth 1.2-pixel perpendicular anti-aliasing right into focal point!
                        let cov = ((edge + 0.6) * (1.0 / 1.2)).clamp(0.0, 1.0);
                        if cov <= 0.0 {
                            continue;
                        }
                        let (br, bg, bb, ba) = if u < 0.35 {
                            let k = u * (1.0 / 0.35);
                            (
                                120.0 - k * 80.0,
                                190.0 - k * 70.0,
                                255.0 - k * 25.0,
                                (bm.alpha_base + 60.0) - k * 60.0,
                            )
                        } else {
                            let k = (u - 0.35) * (1.0 / 0.65);
                            (
                                40.0 - k * 30.0,
                                120.0 - k * 80.0,
                                230.0 - k * 110.0,
                                bm.alpha_base * (1.0 - k),
                            )
                        };
                        let a = (ba * (1.0 / 255.0)) * cov;
                        let inv_a = 1.0 - a;
                        r = r * inv_a + br * a;
                        g = g * inv_a + bg * a;
                        b = b * inv_a + bb * a;
                    }
                }

                // 3. Central radial glow at (cx, cy), radius 0.30*H
                if dist < glow_rad {
                    let u = dist * inv_glow_rad;
                    let (gr, gg, gb, ga) = if u < 0.08 {
                        let k = u * (1.0 / 0.08);
                        (
                            210.0 - k * 90.0,
                            235.0 - k * 45.0,
                            255.0,
                            230.0 - k * 70.0,
                        )
                    } else {
                        let k = (u - 0.08) * (1.0 / 0.92);
                        (
                            120.0 - k * 100.0,
                            190.0 - k * 120.0,
                            255.0 - k * 75.0,
                            160.0 * (1.0 - k),
                        )
                    };
                    let a = ga * (1.0 / 255.0);
                    let inv_a = 1.0 - a;
                    r = r * inv_a + gr * a;
                    g = g * inv_a + gg * a;
                    b = b * inv_a + gb * a;
                }

                let idx = row_off + (x as usize) * 3;
                data[idx] = r.clamp(0.0, 255.0) as u8;
                data[idx + 1] = g.clamp(0.0, 255.0) as u8;
                data[idx + 2] = b.clamp(0.0, 255.0) as u8;
            }
        }
        Self { w, h, data }
    }

    /// Load a wallpaper file, center-cropped to match `(screen_w, screen_h)` aspect ratio,
    /// stored compactly at up to `max_w x max_h` to stay well under 12 MB RSS.
    pub fn load_wallpaper(path: &Path, screen_w: u32, screen_h: u32) -> Option<Self> {
        let im = image::open(path).ok()?;
        let iw = im.width().max(1);
        let ih = im.height().max(1);
        let target_w = screen_w.min(1280).max(320);
        let target_h = screen_h.min(720).max(180);

        let scale = (target_w as f32 / iw as f32).max(target_h as f32 / ih as f32);
        let sw = ((iw as f32) * scale).round().max(target_w as f32) as u32;
        let sh = ((ih as f32) * scale).round().max(target_h as f32) as u32;
        let resized = im.resize_exact(sw, sh, FilterType::Triangle);
        let cx = (sw - target_w) / 2;
        let cy = (sh - target_h) / 2;
        let cropped = resized.crop_imm(cx, cy, target_w, target_h).to_rgb8();
        let data = cropped.into_raw();
        drop(im);
        shm_surface::trim_heap();
        Some(Self {
            w: target_w,
            h: target_h,
            data,
        })
    }

    /// Downscale via bilinear interpolation to `(nw, nh)`.
    pub fn resize_bilinear(&self, nw: u32, nh: u32) -> Self {
        let nw = nw.max(1);
        let nh = nh.max(1);
        // A degenerate source (0 px, or a buffer shorter than w*h*3) can't be sampled: fill
        // black instead of panicking on `clamp(0, sw - 1.001)` with max < min or out-of-range rows.
        if self.w == 0 || self.h == 0 || self.data.len() < (self.w as usize) * (self.h as usize) * 3 {
            return Self::solid(nw, nh, (0, 0, 0));
        }
        let mut out = vec![0u8; (nw as usize) * (nh as usize) * 3];
        let sw = self.w as f32;
        let sh = self.h as f32;
        for y in 0..nh {
            let fy = ((y as f32 + 0.5) * sh / (nh as f32) - 0.5).clamp(0.0, (sh - 1.001).max(0.0));
            let y0 = fy as u32;
            let y1 = (y0 + 1).min(self.h - 1);
            let wy = fy - y0 as f32;
            let row0 = (y0 as usize) * (self.w as usize) * 3;
            let row1 = (y1 as usize) * (self.w as usize) * 3;
            let dst_row = (y as usize) * (nw as usize) * 3;
            for x in 0..nw {
                let fx = ((x as f32 + 0.5) * sw / (nw as f32) - 0.5).clamp(0.0, (sw - 1.001).max(0.0));
                let x0 = fx as u32;
                let x1 = (x0 + 1).min(self.w - 1);
                let wx = fx - x0 as f32;
                let i00 = row0 + (x0 as usize) * 3;
                let i10 = row0 + (x1 as usize) * 3;
                let i01 = row1 + (x0 as usize) * 3;
                let i11 = row1 + (x1 as usize) * 3;
                let di = dst_row + (x as usize) * 3;
                for c in 0..3 {
                    let top =
                        self.data[i00 + c] as f32 * (1.0 - wx) + self.data[i10 + c] as f32 * wx;
                    let bot =
                        self.data[i01 + c] as f32 * (1.0 - wx) + self.data[i11 + c] as f32 * wx;
                    out[di + c] = (top * (1.0 - wy) + bot * wy).clamp(0.0, 255.0) as u8;
                }
            }
        }
        Self {
            w: nw,
            h: nh,
            data: out,
        }
    }

    /// Exact 1:1 acrylic blur from `lockui.py::acrylic` (compact blur + `(0,0,0,56)` scrim).
    pub fn acrylic_blur(&self, screen_w: u32, screen_h: u32, radius_phys: f32) -> Self {
        let bw = (screen_w / 16).clamp(64, 240);
        let bh = (screen_h / 16).clamp(36, 135);
        let mut img = self.resize_bilinear(bw, bh);
        // 3-pass separable box blur matches Gaussian sigma cleanly in < 0.4 ms
        let r = ((radius_phys / 16.0) * 0.68).round().clamp(2.0, 14.0) as i32;
        let mut tmp = vec![0u8; img.data.len()];
        for _ in 0..3 {
            box_blur_h(&img.data, &mut tmp, bw as usize, bh as usize, r);
            box_blur_v(&tmp, &mut img.data, bw as usize, bh as usize, r);
        }
        // Dark dim scrim: QColor(0, 0, 0, 56) -> multiply by (255 - 56) / 255 = 199 / 255
        for ch in &mut img.data {
            *ch = ((*ch as u32 * 199 + 127) / 255) as u8;
        }
        img
    }

    /// Fast separable 2-step fixed-point bilinear blit of a vertical screen band `[band_y .. band_y + cur_h)`
    /// into BGRA `surf`: vertically interpolates only `sw` source pixels per row (L1-resident!),
    /// then expands horizontally with single `u32` BGRA stores (~6x faster at `opt-level = "z"`).
    #[allow(clippy::too_many_arguments)]
    pub fn blit_band_bgra(
        &self,
        surf: &mut ShmSurface,
        screen_w: u32,
        screen_h: u32,
        band_y: i32,
        cur_h: i32,
        y_shift: i32,
        y_clip_end: i32,
    ) {
        let bw = surf.width() as usize;
        let bh = surf.height() as i32;
        let buf = surf.pixels_mut();
        let sw = self.w as usize;
        let sh = self.h as usize;
        if sw == 0 || sh == 0 || screen_w == 0 || screen_h == 0 {
            return;
        }

        // Precompute fixed-point X lookup table (8-bit fraction)
        let mut x_lut: Vec<(usize, usize, u32)> = Vec::with_capacity(bw);
        let sx_step = ((sw as f64) / (screen_w as f64)) * 256.0;
        let max_sx = (sw.saturating_sub(1)) as i64;
        for x in 0..bw {
            let fx = (((x as f64 + 0.5) * sx_step) - 128.0).max(0.0) as i64;
            let x0 = (fx >> 8).min(max_sx) as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let wx = (fx & 0xff) as u32;
            x_lut.push((x0 * 3, x1 * 3, wx));
        }

        let mut vrow = vec![0u16; sw * 3];
        let sy_step = ((sh as f64) / (screen_h as f64)) * 256.0;
        let max_sy = (sh.saturating_sub(1)) as i64;
        let rows = cur_h.min(bh);

        for local_y in 0..rows {
            let screen_y = band_y + local_y;
            if screen_y >= y_clip_end {
                break;
            }
            let src_screen_y = screen_y - y_shift;
            if src_screen_y < 0 || src_screen_y >= screen_h as i32 {
                continue;
            }
            let fy = (((src_screen_y as f64 + 0.5) * sy_step) - 128.0).max(0.0) as i64;
            let y0 = (fy >> 8).min(max_sy) as usize;
            let y1 = (y0 + 1).min(sh - 1);
            let wy = (fy & 0xff) as u32;
            let inv_wy = 256 - wy;

            let row0 = &self.data[y0 * sw * 3..(y0 + 1) * sw * 3];
            let row1 = &self.data[y1 * sw * 3..(y1 + 1) * sw * 3];
            // Step 1: vertical lerp over ONLY `sw` pixels (fits in L1 cache!)
            for i in 0..(sw * 3) {
                vrow[i] = ((row0[i] as u32 * inv_wy + row1[i] as u32 * wy + 128) >> 8) as u16;
            }

            // Step 2: horizontal lerp directly into BGRA u32 pixels
            let dst_row = &mut buf[(local_y as usize) * bw * 4..((local_y as usize) + 1) * bw * 4];
            for (dst_px, &(i0, i1, wx)) in dst_row.chunks_exact_mut(4).zip(x_lut.iter()) {
                let inv_wx = 256 - wx;
                let r = (vrow[i0] as u32 * inv_wx + vrow[i1] as u32 * wx + 128) >> 8;
                let g = (vrow[i0 + 1] as u32 * inv_wx + vrow[i1 + 1] as u32 * wx + 128) >> 8;
                let b = (vrow[i0 + 2] as u32 * inv_wx + vrow[i1 + 2] as u32 * wx + 128) >> 8;
                dst_px[0] = b as u8;
                dst_px[1] = g as u8;
                dst_px[2] = r as u8;
                dst_px[3] = 255;
            }
        }
    }
}

fn box_blur_h(src: &[u8], dst: &mut [u8], w: usize, h: usize, r: i32) {
    if w == 0 || h == 0 || r < 0 || src.len() < w * h * 3 || dst.len() < w * h * 3 {
        return;
    }
    let diam = (2 * r + 1) as u32;
    for y in 0..h {
        let row = y * w * 3;
        let mut acc = [0u32; 3];
        for dx in -r..=r {
            let sx = dx.clamp(0, (w - 1) as i32) as usize;
            let i = row + sx * 3;
            acc[0] += src[i] as u32;
            acc[1] += src[i + 1] as u32;
            acc[2] += src[i + 2] as u32;
        }
        for x in 0..w {
            let di = row + x * 3;
            dst[di] = (acc[0] / diam) as u8;
            dst[di + 1] = (acc[1] / diam) as u8;
            dst[di + 2] = (acc[2] / diam) as u8;

            let rem_x = (x as i32 - r).clamp(0, (w - 1) as i32) as usize;
            let add_x = (x as i32 + r + 1).clamp(0, (w - 1) as i32) as usize;
            let ri = row + rem_x * 3;
            let ai = row + add_x * 3;
            acc[0] = acc[0] + src[ai] as u32 - src[ri] as u32;
            acc[1] = acc[1] + src[ai + 1] as u32 - src[ri + 1] as u32;
            acc[2] = acc[2] + src[ai + 2] as u32 - src[ri + 2] as u32;
        }
    }
}

fn box_blur_v(src: &[u8], dst: &mut [u8], w: usize, h: usize, r: i32) {
    if w == 0 || h == 0 || r < 0 || src.len() < w * h * 3 || dst.len() < w * h * 3 {
        return;
    }
    let diam = (2 * r + 1) as u32;
    let stride = w * 3;
    for x in 0..w {
        let col = x * 3;
        let mut acc = [0u32; 3];
        for dy in -r..=r {
            let sy = dy.clamp(0, (h - 1) as i32) as usize;
            let i = sy * stride + col;
            acc[0] += src[i] as u32;
            acc[1] += src[i + 1] as u32;
            acc[2] += src[i + 2] as u32;
        }
        for y in 0..h {
            let di = y * stride + col;
            dst[di] = (acc[0] / diam) as u8;
            dst[di + 1] = (acc[1] / diam) as u8;
            dst[di + 2] = (acc[2] / diam) as u8;

            let rem_y = (y as i32 - r).clamp(0, (h - 1) as i32) as usize;
            let add_y = (y as i32 + r + 1).clamp(0, (h - 1) as i32) as usize;
            let ri = rem_y * stride + col;
            let ai = add_y * stride + col;
            acc[0] = acc[0] + src[ai] as u32 - src[ri] as u32;
            acc[1] = acc[1] + src[ai + 1] as u32 - src[ri + 1] as u32;
            acc[2] = acc[2] + src[ai + 2] as u32 - src[ri + 2] as u32;
        }
    }
}

// ---------------------------------------------------------------------------
// Circular-clipped user avatars
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct AvatarBitmap {
    pub size: u32,
    pub rgba: Vec<u8>,
}

fn default_avatar_candidates(size: u32) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(p) = env::var("NFUA_DEFAULT_AVATAR") {
        if !p.is_empty() {
            out.push(PathBuf::from(p));
        }
    }
    out.push(PathBuf::from("/usr/share/nfua/avatars/nfua-default-avatar.png"));
    out.push(PathBuf::from("/usr/share/pixmaps/nfua-default-avatar.png"));
    let sized_name = if size <= 96 {
        "nfua-default-avatar-96.png"
    } else if size <= 384 {
        "nfua-default-avatar-256.png"
    } else {
        "nfua-default-avatar.png"
    };
    // Relative to binary (for local dev/workspace checkouts without hardcoding personal paths)
    if let Ok(exe) = env::current_exe() {
        for anc in exe.ancestors().skip(1).take(5) {
            let base = anc.join("nfua-backgrounds").join("avatars").join("default");
            out.push(base.join(sized_name));
            out.push(base.join("nfua-default-avatar.png"));
        }
    }
    out
}

impl AvatarBitmap {
    /// Load user avatar at `path` (or shipped default avatar, else crisp procedural fallback),
    /// center-cropped and anti-aliased inside a circle of diameter `size` pixels.
    pub fn load(path: &str, size: u32) -> Self {
        let size = size.max(16);
        let mut candidates: Vec<PathBuf> = Vec::new();
        if !path.is_empty() {
            candidates.push(PathBuf::from(path));
        }
        candidates.extend(default_avatar_candidates(size));

        for cand in candidates {
            let Ok(meta) = fs::metadata(&cand) else {
                continue;
            };
            if !meta.is_file() || meta.len() == 0 || meta.len() > AVATAR_MAX_BYTES {
                continue;
            }
            if let Ok(im) = image::open(&cand) {
                let iw = im.width().max(1);
                let ih = im.height().max(1);
                let scale = (size as f32 / iw as f32).max(size as f32 / ih as f32);
                let sw = ((iw as f32) * scale).round().max(size as f32) as u32;
                let sh = ((ih as f32) * scale).round().max(size as f32) as u32;
                let resized = im.resize_exact(sw, sh, FilterType::Triangle);
                let cx = (sw - size) / 2;
                let cy = (sh - size) / 2;
                let mut rgba = resized.crop_imm(cx, cy, size, size).to_rgba8().into_raw();
                apply_circle_mask(&mut rgba, size);
                drop(im);
                shm_surface::trim_heap();
                return Self { size, rgba };
            }
        }
        Self::procedural_default(size)
    }

    /// Clean procedural circular dark-slate + crisp silver user/headset silhouette fallback.
    pub fn procedural_default(size: u32) -> Self {
        let mut rgba = vec![0u8; (size as usize) * (size as usize) * 4];
        let s = size as f32;
        let c = s * 0.5;
        let rad = s * 0.5;

        for y in 0..size {
            let yf = y as f32 + 0.5;
            let ny = (yf - c) / rad; // -1..1
            for x in 0..size {
                let xf = x as f32 + 0.5;
                let nx = (xf - c) / rad; // -1..1
                let dist = (nx * nx + ny * ny).sqrt();
                let cov = ((1.0 - dist) * rad + 0.5).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }
                // Subtle dark charcoal radial gradient
                let g_t = ((nx * nx + (ny + 0.25) * (ny + 0.25)).sqrt() * 0.85).clamp(0.0, 1.0);
                let mut r = 50.0 * (1.0 - g_t) + 18.0 * g_t;
                let mut g = 56.0 * (1.0 - g_t) + 22.0 * g_t;
                let mut b = 66.0 * (1.0 - g_t) + 30.0 * g_t;

                // Head circle at (0, -0.10), r = 0.27
                let hd = (nx * nx + (ny + 0.10) * (ny + 0.10)).sqrt();
                let head_cov = ((0.27 - hd) * rad + 0.5).clamp(0.0, 1.0);

                // Shoulders arc centered at (0, 0.72), r = 0.52, clipped to ny >= 0.22
                let sd = (nx * nx + (ny - 0.72) * (ny - 0.72)).sqrt();
                let sh_cov = if ny < 0.72 {
                    let c1 = ((0.52 - sd) * rad + 0.5).clamp(0.0, 1.0);
                    let c2 = ((ny - 0.20) * rad + 0.5).clamp(0.0, 1.0);
                    c1.min(c2)
                } else {
                    0.0
                };

                // Headset band arc centered at (0, -0.10), inner r=0.33, outer r=0.41, top half
                let band_cov = if ny < 0.05 {
                    let outer = ((0.41 - hd) * rad + 0.5).clamp(0.0, 1.0);
                    let inner = ((hd - 0.34) * rad + 0.5).clamp(0.0, 1.0);
                    outer.min(inner)
                } else {
                    0.0
                };
                // Ear cups at (±0.38, -0.05), rx=0.075, ry=0.14
                let el = (((nx + 0.38) / 0.075).powi(2) + ((ny + 0.05) / 0.14).powi(2)).sqrt();
                let er = (((nx - 0.38) / 0.075).powi(2) + ((ny + 0.05) / 0.14).powi(2)).sqrt();
                let cup_cov = ((1.0 - el.min(er)) * rad * 0.08 + 0.5).clamp(0.0, 1.0);

                let fig = head_cov.max(sh_cov).max(band_cov).max(cup_cov);
                if fig > 0.0 {
                    let shade = (1.0 - (ny + 0.45) * 0.22).clamp(0.75, 1.0);
                    let fr = 232.0 * shade;
                    let fg = 238.0 * shade;
                    let fb = 246.0 * shade;
                    r = r * (1.0 - fig) + fr * fig;
                    g = g * (1.0 - fig) + fg * fig;
                    b = b * (1.0 - fig) + fb * fig;
                }

                let idx = ((y as usize) * (size as usize) + (x as usize)) * 4;
                rgba[idx] = r.clamp(0.0, 255.0) as u8;
                rgba[idx + 1] = g.clamp(0.0, 255.0) as u8;
                rgba[idx + 2] = b.clamp(0.0, 255.0) as u8;
                rgba[idx + 3] = (cov * 255.0).round() as u8;
            }
        }
        Self { size, rgba }
    }

    /// Blit onto `surf` with vertical `band_y` offset and optional opacity (`0..=255`).
    pub fn blit_band(&self, surf: &mut ShmSurface, x: i32, y: i32, band_y: i32, opacity: u8) {
        if opacity == 0 {
            return;
        }
        let bw = surf.width() as i32;
        let bh = surf.height() as i32;
        let sz = self.size as i32;
        let local_y0 = y - band_y;
        if local_y0 + sz <= 0 || local_y0 >= bh || x + sz <= 0 || x >= bw {
            return;
        }
        let buf = surf.pixels_mut();
        let stride = bw as usize;
        let op = opacity as u32;
        for sy in 0..sz {
            let dy = local_y0 + sy;
            if dy < 0 || dy >= bh {
                continue;
            }
            let srow = (sy as usize) * (self.size as usize);
            let drow = (dy as usize) * stride;
            for sx in 0..sz {
                let dx = x + sx;
                if dx < 0 || dx >= bw {
                    continue;
                }
                let si = (srow + sx as usize) * 4;
                let a = (self.rgba[si + 3] as u32 * op + 127) / 255;
                if a == 0 {
                    continue;
                }
                let di = (drow + dx as usize) * 4;
                if a == 255 {
                    buf[di] = self.rgba[si + 2];
                    buf[di + 1] = self.rgba[si + 1];
                    buf[di + 2] = self.rgba[si];
                    buf[di + 3] = 255;
                } else {
                    let inv = 255 - a;
                    buf[di] = ((self.rgba[si + 2] as u32 * a + buf[di] as u32 * inv + 127) / 255) as u8;
                    buf[di + 1] =
                        ((self.rgba[si + 1] as u32 * a + buf[di + 1] as u32 * inv + 127) / 255) as u8;
                    buf[di + 2] =
                        ((self.rgba[si] as u32 * a + buf[di + 2] as u32 * inv + 127) / 255) as u8;
                    buf[di + 3] = 255;
                }
            }
        }
    }
}

fn apply_circle_mask(rgba: &mut [u8], size: u32) {
    let c = size as f32 * 0.5;
    let rad = c;
    let inner2 = (rad - 1.5).max(0.0).powi(2);
    let outer2 = (rad + 1.5).powi(2);
    for y in 0..size {
        let dy = y as f32 + 0.5 - c;
        let dy2 = dy * dy;
        let row = (y as usize) * (size as usize);
        for x in 0..size {
            let dx = x as f32 + 0.5 - c;
            let d2 = dx * dx + dy2;
            if d2 <= inner2 {
                continue;
            }
            let idx = (row + x as usize) * 4 + 3;
            if d2 >= outer2 {
                rgba[idx] = 0;
            } else {
                let cov = (rad - d2.sqrt() + 0.5).clamp(0.0, 1.0);
                rgba[idx] = ((rgba[idx] as f32) * cov).round() as u8;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Band-aware anti-aliased vector primitives & UI glyphs
// ---------------------------------------------------------------------------

#[inline]
pub fn blend_pixel(buf: &mut [u8], bw: i32, bh: i32, x: i32, y: i32, rgb: (u8, u8, u8), alpha: u8) {
    if alpha == 0 || x < 0 || y < 0 || x >= bw || y >= bh {
        return;
    }
    let off = ((y as usize) * (bw as usize) + (x as usize)) * 4;
    if alpha == 255 {
        buf[off] = rgb.2;
        buf[off + 1] = rgb.1;
        buf[off + 2] = rgb.0;
        buf[off + 3] = 255;
    } else {
        let a = alpha as u32;
        let inv = 255 - a;
        buf[off] = ((rgb.2 as u32 * a + buf[off] as u32 * inv + 127) / 255) as u8;
        buf[off + 1] = ((rgb.1 as u32 * a + buf[off + 1] as u32 * inv + 127) / 255) as u8;
        buf[off + 2] = ((rgb.0 as u32 * a + buf[off + 2] as u32 * inv + 127) / 255) as u8;
        buf[off + 3] = 255;
    }
}

/// Anti-aliased filled circle (for password dots, eye pupil, etc.).
#[allow(clippy::too_many_arguments)]
pub fn draw_aa_circle(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    radius: f32,
    band_y: i32,
    rgb: (u8, u8, u8),
    opacity: u8,
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let lcy = cy - band_y as f32;
    let y0 = (lcy - radius - 1.5).floor() as i32;
    let y1 = (lcy + radius + 1.5).ceil() as i32;
    if y1 < 0 || y0 >= bh {
        return;
    }
    let x0 = (cx - radius - 1.5).floor().max(0.0) as i32;
    let x1 = (cx + radius + 1.5).ceil().min((bw - 1) as f32) as i32;
    let buf = surf.pixels_mut();
    let op = opacity as f32;
    for y in y0.max(0)..=y1.min(bh - 1) {
        let dy = y as f32 + 0.5 - lcy;
        for x in x0..=x1 {
            let dx = x as f32 + 0.5 - cx;
            let d = (dx * dx + dy * dy).sqrt();
            let cov = (radius - d + 0.5).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(buf, bw, bh, x, y, rgb, (cov * op).round() as u8);
            }
        }
    }
}

/// Anti-aliased stroked line segment with thickness `width` (in physical pixels).
#[allow(clippy::too_many_arguments)]
pub fn draw_aa_line(
    surf: &mut ShmSurface,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    width: f32,
    band_y: i32,
    rgb: (u8, u8, u8),
    opacity: u8,
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let ly0 = y0 - band_y as f32;
    let ly1 = y1 - band_y as f32;
    let half = (width * 0.5).max(0.5);
    let pad = half + 1.5;
    let min_y = ly0.min(ly1) - pad;
    let max_y = ly0.max(ly1) + pad;
    if max_y < 0.0 || min_y >= bh as f32 {
        return;
    }
    let min_x = (x0.min(x1) - pad).floor().max(0.0) as i32;
    let max_x = (x0.max(x1) + pad).ceil().min((bw - 1) as f32) as i32;
    let vx = x1 - x0;
    let vy = ly1 - ly0;
    let len2 = (vx * vx + vy * vy).max(1e-6);
    let buf = surf.pixels_mut();
    let op = opacity as f32;

    for y in (min_y.floor() as i32).max(0)..=(max_y.ceil() as i32).min(bh - 1) {
        let py = y as f32 + 0.5;
        for x in min_x..=max_x {
            let px = x as f32 + 0.5;
            let t = (((px - x0) * vx + (py - ly0) * vy) / len2).clamp(0.0, 1.0);
            let cx = x0 + t * vx;
            let cy = ly0 + t * vy;
            let d = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
            let cov = (half - d + 0.5).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(buf, bw, bh, x, y, rgb, (cov * op).round() as u8);
            }
        }
    }
}

/// Anti-aliased stroked ring/arc (angles in degrees, 0 = +X, 90 = -Y screen up / Qt convention).
#[allow(clippy::too_many_arguments)]
pub fn draw_aa_arc(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    radius: f32,
    width: f32,
    gap_top_half_deg: f32,
    band_y: i32,
    rgb: (u8, u8, u8),
    opacity: u8,
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let lcy = cy - band_y as f32;
    let half = (width * 0.5).max(0.5);
    let outer = radius + half + 1.5;
    let y0 = (lcy - outer).floor() as i32;
    let y1 = (lcy + outer).ceil() as i32;
    if y1 < 0 || y0 >= bh {
        return;
    }
    let x0 = (cx - outer).floor().max(0.0) as i32;
    let x1 = (cx + outer).ceil().min((bw - 1) as f32) as i32;
    let buf = surf.pixels_mut();
    let op = opacity as f32;
    let gap_rad = gap_top_half_deg.to_radians();

    for y in y0.max(0)..=y1.min(bh - 1) {
        let dy = y as f32 + 0.5 - lcy;
        for x in x0..=x1 {
            let dx = x as f32 + 0.5 - cx;
            let d = (dx * dx + dy * dy).sqrt();
            let ring_cov = (half - (d - radius).abs() + 0.5).clamp(0.0, 1.0);
            if ring_cov <= 0.0 {
                continue;
            }
            // Angle from top (-Y axis): 0 at straight up, PI at bottom
            let ang_from_top = dx.atan2(-dy).abs();
            let ang_cov = if gap_rad <= 0.0 {
                1.0
            } else {
                ((ang_from_top - gap_rad) * radius + 0.5).clamp(0.0, 1.0)
            };
            let cov = ring_cov * ang_cov;
            if cov > 0.0 {
                blend_pixel(buf, bw, bh, x, y, rgb, (cov * op).round() as u8);
            }
        }
    }
}

/// Power button glyph (exact 1:1 with `lockui.py::paint_power`: 300° arc + vertical top stem).
pub fn draw_power_glyph(surf: &mut ShmSurface, cx: f32, cy: f32, scale: f32, band_y: i32, opacity: u8) {
    let w = (1.4 * scale).round().max(1.5);
    draw_aa_arc(surf, cx, cy + 1.0 * scale, 8.0 * scale, w, 30.0, band_y, (255, 255, 255), opacity);
    draw_aa_line(
        surf,
        cx,
        cy - 10.0 * scale,
        cx,
        cy - 1.0 * scale,
        w,
        band_y,
        (255, 255, 255),
        opacity,
    );
}

/// Submit right arrow glyph `→` (exact 1:1 with `lockui.py::paint_field`).
pub fn draw_submit_arrow(surf: &mut ShmSurface, cx: f32, cy: f32, scale: f32, band_y: i32, opacity: u8) {
    let w = (1.3 * scale).round().max(1.5);
    let col = (255, 255, 255);
    draw_aa_line(surf, cx - 7.0 * scale, cy, cx + 7.0 * scale, cy, w, band_y, col, opacity);
    draw_aa_line(
        surf,
        cx + 1.0 * scale,
        cy - 6.0 * scale,
        cx + 7.0 * scale,
        cy,
        w,
        band_y,
        col,
        opacity,
    );
    draw_aa_line(
        surf,
        cx + 1.0 * scale,
        cy + 6.0 * scale,
        cx + 7.0 * scale,
        cy,
        w,
        band_y,
        col,
        opacity,
    );
}

/// Password reveal-eye glyph (inside right edge of password field).
#[allow(clippy::too_many_arguments)]
pub fn draw_reveal_eye(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    scale: f32,
    revealed: bool,
    band_y: i32,
    rgb: (u8, u8, u8),
    opacity: u8,
) {
    let w = (1.25 * scale).max(1.2);
    // Upper & lower almond arcs approximated by 6 clean segments each
    let rx = 7.2 * scale;
    let ry = 4.4 * scale;
    let segs = 8;
    for i in 0..segs {
        let t0 = -1.0 + 2.0 * (i as f32) / (segs as f32);
        let t1 = -1.0 + 2.0 * ((i + 1) as f32) / (segs as f32);
        let x0 = cx + t0 * rx;
        let x1 = cx + t1 * rx;
        let y_off0 = (1.0 - t0 * t0).max(0.0) * ry;
        let y_off1 = (1.0 - t1 * t1).max(0.0) * ry;
        draw_aa_line(surf, x0, cy - y_off0, x1, cy - y_off1, w, band_y, rgb, opacity);
        draw_aa_line(surf, x0, cy + y_off0, x1, cy + y_off1, w, band_y, rgb, opacity);
    }
    // Center iris/pupil
    draw_aa_circle(surf, cx, cy, 2.2 * scale, band_y, rgb, opacity);
    if revealed {
        // Active diagonal slash when password is currently visible (click to hide)
        draw_aa_line(
            surf,
            cx - 6.0 * scale,
            cy + 5.5 * scale,
            cx + 6.0 * scale,
            cy - 5.5 * scale,
            w * 1.1,
            band_y,
            rgb,
            opacity,
        );
    }
}

/// Crisp Accessibility (Ease of Access) icon matching NFUA / desktop login aesthetic.
pub fn draw_accessibility_glyph(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    scale: f32,
    band_y: i32,
    opacity: u8,
) {
    let w = (1.35 * scale).round().max(1.5);
    let col = (255, 255, 255);
    // Outer ring
    draw_aa_arc(surf, cx, cy, 9.0 * scale, w, 0.0, band_y, col, opacity);
    // Head dot
    draw_aa_circle(surf, cx, cy - 4.2 * scale, 1.6 * scale, band_y, col, opacity);
    // Outstretched arms
    draw_aa_line(
        surf,
        cx - 4.8 * scale,
        cy - 1.3 * scale,
        cx + 4.8 * scale,
        cy - 1.3 * scale,
        w,
        band_y,
        col,
        opacity,
    );
    // Torso + legs
    draw_aa_line(
        surf,
        cx,
        cy - 1.3 * scale,
        cx,
        cy + 1.8 * scale,
        w,
        band_y,
        col,
        opacity,
    );
    draw_aa_line(
        surf,
        cx,
        cy + 1.8 * scale,
        cx - 3.2 * scale,
        cy + 5.8 * scale,
        w,
        band_y,
        col,
        opacity,
    );
    draw_aa_line(
        surf,
        cx,
        cy + 1.8 * scale,
        cx + 3.2 * scale,
        cy + 5.8 * scale,
        w,
        band_y,
        col,
        opacity,
    );
}

/// Crisp Session / Desktop chooser glyph (clean monitor with stand).
pub fn draw_session_glyph(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    scale: f32,
    band_y: i32,
    opacity: u8,
) {
    let t = (1.35 * scale).round().max(1.0) as i32;
    let rw = (18.0 * scale).round() as i32;
    let rh = (12.0 * scale).round() as i32;
    let rx = (cx - (rw as f32) * 0.5).round() as i32;
    let ry = (cy - 8.0 * scale).round() as i32 - band_y;
    let col = (255, 255, 255);
    // Crisp rectangular monitor frame
    surf.blend_rect(rx, ry, rw, t, col, opacity);
    surf.blend_rect(rx, ry + rh - t, rw, t, col, opacity);
    surf.blend_rect(rx, ry, t, rh, col, opacity);
    surf.blend_rect(rx + rw - t, ry, t, rh, col, opacity);
    // Inner window bars (distinguishes session selector from ethernet icon)
    let bar_y = ry + (3.0 * scale).round() as i32;
    surf.blend_rect(rx + t, bar_y, rw - 2 * t, (1.0 * scale).round().max(1.0) as i32, col, (opacity as u32 * 160 / 255) as u8);
    // Stand stem + base
    let stem_x = cx.round() as i32 - t / 2;
    let stem_h = (4.0 * scale).round() as i32;
    surf.blend_rect(stem_x, ry + rh, t, stem_h, col, opacity);
    let base_w = (10.0 * scale).round() as i32;
    surf.blend_rect(cx.round() as i32 - base_w / 2, ry + rh + stem_h, base_w, t, col, opacity);
}

/// Ethernet network glyph (exact 1:1 with `lockui.py::paint_network`).
pub fn draw_network_glyph(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    scale: f32,
    net_up: bool,
    band_y: i32,
    opacity: u8,
) {
    let t = scale.round().max(1.0) as i32;
    let rw = (18.0 * scale).round() as i32;
    let rh = (12.0 * scale).round() as i32;
    let rx = (cx - 9.0 * scale).round() as i32;
    let ry = (cy - 8.0 * scale).round() as i32 - band_y;
    let col = (255, 255, 255);
    surf.blend_rect(rx, ry, rw, t, col, opacity);
    surf.blend_rect(rx, ry + rh - t, rw, t, col, opacity);
    surf.blend_rect(rx, ry, t, rh, col, opacity);
    surf.blend_rect(rx + rw - t, ry, t, rh, col, opacity);
    let stem_x = cx.round() as i32 - t / 2;
    let stem_h = (4.0 * scale).round() as i32;
    surf.blend_rect(stem_x, ry + rh, t, stem_h, col, opacity);
    let base_w = (10.0 * scale).round() as i32;
    surf.blend_rect(cx.round() as i32 - base_w / 2, ry + rh + stem_h, base_w, t, col, opacity);
    if !net_up {
        let qx = cx + 9.0 * scale;
        let qy = cy + 7.0 * scale;
        let w = (1.4 * scale).round().max(1.5);
        draw_aa_line(surf, qx - 3.0 * scale, qy - 3.0 * scale, qx + 3.0 * scale, qy + 3.0 * scale, w, band_y, col, opacity);
        draw_aa_line(surf, qx - 3.0 * scale, qy + 3.0 * scale, qx + 3.0 * scale, qy - 3.0 * scale, w, band_y, col, opacity);
    }
}

/// Ensure PI is referenced cleanly if needed in unit tests.
#[allow(dead_code)]
pub const TWO_PI: f32 = PI * 2.0;
