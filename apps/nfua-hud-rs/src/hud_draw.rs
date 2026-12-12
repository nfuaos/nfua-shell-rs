//! 1-bit hard-pixel modern esports HUD rasterizer for `nfua-hud` v3.
//!
//! Supports 6 presets (`Minimal`, `Minimalist`, `Horizontal`, `Compact`, `Esports`, `Full`),
//! 5 curated themes, 0-100% background opacity, Sparkline or Bar frametime graphs,
//! live scheduler badge (`nfua-sched` / `EEVDF`), FPS limiter badge, and post-benchmark
//! summary toast — all rendered with strict 90° sharp corners (`rx = 0`) and zero blurry AA.
//!
//! Every layout constant is written in logical 1x pixels (`N * s`). At an atlas level `t`
//! (1x, 1.25x … 3.5x) a constant becomes `round_half_up(N * t)` physical pixels, glyphs come
//! from the native 1-bit atlas of that level, and 1-px strokes become `round(t).max(1)`. At
//! 1x / 2x this is exactly `N` / `2N`, so the shipped output stays byte-identical.

use std::ops::{Add, Mul, Sub};

use crate::config::{GraphMode, GraphScale, HudConfig, HudPreset, HudTheme, ScaleMode, ThemePalette};
use crate::font_atlas::{atlas_a8_at, atlas_at, glyph_in, FontTier, Glyph};

pub const GRAPH_SAMPLES: usize = 120;

/// Render scale at one atlas level (permille of the 1x atlas). See the module docs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sc {
    milli: i32,
}

impl Sc {
    fn new(milli: u32) -> Self {
        Self { milli: milli as i32 }
    }

    /// Logical px -> physical px, round half up (exact for 1x / 2x).
    #[inline]
    fn px(self, n: i32) -> i32 {
        (n as i64 * self.milli as i64 + 500).div_euclid(1000) as i32
    }

    /// A 1-px logical stroke: `round(t)`, never thinner than one physical pixel.
    #[inline]
    fn one(self) -> i32 {
        self.px(1).max(1)
    }

    #[inline]
    fn glyph(self, tier: FontTier, ch: char) -> (&'static Glyph, &'static [u8]) {
        let (_, glyphs, bits) = atlas_at(tier, self.milli as u32);
        (glyph_in(glyphs, ch), bits)
    }

    /// 8-bit coverage glyph (Smooth text): same advance as [`Sc::glyph`], `w * h` alpha bytes.
    #[inline]
    fn glyph_a8(self, tier: FontTier, ch: char) -> (&'static Glyph, &'static [u8]) {
        let (_, glyphs, alpha) = atlas_a8_at(tier, self.milli as u32);
        (glyph_in(glyphs, ch), alpha)
    }

    #[inline]
    fn line_h(self, tier: FontTier) -> i32 {
        atlas_at(tier, self.milli as u32).0
    }

    /// Top of the ink of `ch` below the line top.
    fn ink_top(self, tier: FontTier, ch: char) -> i32 {
        self.glyph(tier, ch).0.y_off as i32
    }

    /// Vertical offset of a superscript `Sm` unit next to an `Md` value. Upper-case units align
    /// their cap top with the digits' top; lower-case units align their x-height top with it,
    /// one pixel lower below 1.5x (the hand-tuned 1x layout). Reproduces the shipped 1x / 2x
    /// offsets exactly (lower -2 / -2, upper -1 / +1).
    fn superscript_dy(self, unit_is_lower: bool) -> i32 {
        let digit_top = self.ink_top(FontTier::Md, '0');
        if unit_is_lower {
            digit_top - self.ink_top(FontTier::Sm, 'x') + i32::from(self.milli < 1500)
        } else {
            digit_top - self.ink_top(FontTier::Sm, 'M')
        }
    }

    /// NFUA 3x3 logo: integer cell and gap sizes at every level (strict 90° squares).
    fn logo_cells(self) -> (i32, i32) {
        (self.px(3), self.one())
    }

    fn logo_w(self) -> i32 {
        let (sq, gap) = self.logo_cells();
        3 * sq + 2 * gap
    }
}

impl Mul<Sc> for i32 {
    type Output = i32;
    #[inline]
    fn mul(self, s: Sc) -> i32 {
        s.px(self)
    }
}

impl Add<Sc> for i32 {
    type Output = i32;
    #[inline]
    fn add(self, s: Sc) -> i32 {
        self + s.one()
    }
}

impl Sub<Sc> for i32 {
    type Output = i32;
    #[inline]
    fn sub(self, s: Sc) -> i32 {
        self - s.one()
    }
}

/// Legacy constants kept for backwards compatibility in tests.
pub const HUD_W_1X: u32 = 296;
pub const HUD_H_1X: u32 = 166;
pub const HUD_W_2X: u32 = HUD_W_1X * 2;
pub const HUD_H_2X: u32 = HUD_H_1X * 2;

#[derive(Clone)]
pub struct HudSnapshot {
    pub fps: f32,
    pub avg_fps: f32,
    pub ft_ms: f32,
    pub min_ft_ms: f32,
    pub max_ft_ms: f32,
    pub low_1_fps: f32,
    pub low_01_fps: f32,
    pub api_name: String,
    pub gpu_temp: u32,
    pub gpu_load: u32,
    pub gpu_mhz: u32,
    pub gpu_mem_mhz: u32,
    pub gpu_watts: f32,
    pub gpu_vram_gib: f32,
    pub gpu_vram_total_gib: f32,
    pub gpu_fan_pct: u32,
    pub cpu_temp: u32,
    pub cpu_load: u32,
    pub cpu_mhz: u32,
    pub cpu_watts: f32,
    pub ram_used_gib: f32,
    pub ram_total_gib: f32,
    pub scheduler: String,
    pub resolution: String,
    pub clock_hm: String,
    pub recording: bool,
    pub rec_elapsed_s: u32,
    pub rec_total_s: u32,
    pub toast_text: String,
    pub graph_ms: [f32; GRAPH_SAMPLES],
}

impl Default for HudSnapshot {
    fn default() -> Self {
        Self {
            fps: 0.0,
            avg_fps: 0.0,
            ft_ms: 0.0,
            min_ft_ms: 0.0,
            max_ft_ms: 0.0,
            low_1_fps: 0.0,
            low_01_fps: 0.0,
            api_name: "VULKAN".into(),
            gpu_temp: 0,
            gpu_load: 0,
            gpu_mhz: 0,
            gpu_mem_mhz: 0,
            gpu_watts: 0.0,
            gpu_vram_gib: 0.0,
            gpu_vram_total_gib: 0.0,
            gpu_fan_pct: 0,
            cpu_temp: 0,
            cpu_load: 0,
            cpu_mhz: 0,
            cpu_watts: 0.0,
            ram_used_gib: 0.0,
            ram_total_gib: 0.0,
            scheduler: String::new(),
            resolution: String::new(),
            clock_hm: String::new(),
            recording: false,
            rec_elapsed_s: 0,
            rec_total_s: 0,
            toast_text: String::new(),
            graph_ms: [0.0; GRAPH_SAMPLES],
        }
    }
}

// Iconic Minimalist floating preset colors (crisp outlined text over transparent background).
const MIN_OUTLINE: [u8; 4] = [0, 0, 0, 255];
const MIN_WHITE: [u8; 4] = [244, 247, 252, 255];
const MIN_GPU_GREEN: [u8; 4] = [46, 230, 107, 255];    // #2EE66B
const MIN_CPU_CYAN: [u8; 4] = [56, 182, 255, 255];     // #38B6FF
const MIN_VRAM_PURPLE: [u8; 4] = [155, 123, 255, 255]; // #9B7BFF
const MIN_RAM_PINK: [u8; 4] = [232, 93, 156, 255];     // #E85D9C
const MIN_AMBER: [u8; 4] = [245, 166, 35, 255];        // #F5A623

/// Minimalist preset colours: the classic multi-colour set, or the active theme's own roles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MinInk {
    gpu: [u8; 4],
    cpu: [u8; 4],
    vram: [u8; 4],
    ram: [u8; 4],
    /// API / AVG / 1% / 0.1% / Frametime labels and the CAP badge.
    accent: [u8; 4],
    /// The FPS value (primary highlight).
    fps: [u8; 4],
    /// Values and units.
    value: [u8; 4],
    sched: [u8; 4],
}

fn opaque(c: [u8; 4]) -> [u8; 4] {
    [c[0], c[1], c[2], 255]
}

fn minimalist_ink(theme: HudTheme, pal: &ThemePalette) -> MinInk {
    match theme {
        HudTheme::ClassicMulti => MinInk {
            gpu: MIN_GPU_GREEN,
            cpu: MIN_CPU_CYAN,
            vram: MIN_VRAM_PURPLE,
            ram: MIN_RAM_PINK,
            accent: MIN_AMBER,
            fps: MIN_AMBER,
            value: MIN_WHITE,
            sched: MIN_CPU_CYAN,
        },
        _ => MinInk {
            gpu: opaque(pal.gpu),
            cpu: opaque(pal.cpu),
            vram: opaque(pal.sys),
            ram: opaque(pal.ram),
            accent: opaque(pal.rail),
            fps: opaque(pal.rail),
            value: opaque(pal.text),
            sched: opaque(pal.cpu),
        },
    }
}

struct Canvas<'a> {
    buf: &'a mut [u8],
    w: i32,
    h: i32,
    /// Glyph / outline pixels that fell outside the canvas (layout bug detector for tests).
    clipped: u32,
    /// Smooth text: 8-bit anti-aliased glyphs + soft outline (`HudConfig::text_smooth`).
    smooth: bool,
}

/// Coverage of one text run (max of overlapping glyphs), grown by `pad` px on every side.
struct RunMask {
    x: i32,
    y: i32,
    w: usize,
    h: usize,
    cov: Vec<u8>,
}

/// Separable square (Chebyshev radius `r`) grey-scale dilation: every pixel becomes the
/// largest coverage within `r` px. Soft edges stay soft; corners stay 90°.
fn dilate_square(src: &[u8], w: usize, h: usize, r: usize) -> Vec<u8> {
    let mut tmp = vec![0u8; w * h];
    for y in 0..h {
        let row = &src[y * w..(y + 1) * w];
        for x in 0..w {
            let lo = x.saturating_sub(r);
            let hi = (x + r + 1).min(w);
            tmp[y * w + x] = row[lo..hi].iter().copied().max().unwrap_or(0);
        }
    }
    let mut out = vec![0u8; w * h];
    for x in 0..w {
        for y in 0..h {
            let lo = y.saturating_sub(r);
            let hi = (y + r + 1).min(h);
            out[y * w + x] = (lo..hi).map(|yy| tmp[yy * w + x]).max().unwrap_or(0);
        }
    }
    out
}

#[inline]
fn finite_pos(v: f32) -> f32 {
    if v.is_finite() && v > 0.0 { v } else { 0.0 }
}

impl<'a> Canvas<'a> {
    #[inline]
    fn put(&mut self, x: i32, y: i32, rgba: [u8; 4]) {
        if x < 0 || y < 0 || x >= self.w || y >= self.h {
            self.clipped += 1;
            return;
        }
        let off = ((y * self.w + x) * 4) as usize;
        self.buf[off] = rgba[0];
        self.buf[off + 1] = rgba[1];
        self.buf[off + 2] = rgba[2];
        self.buf[off + 3] = rgba[3];
    }

    /// Exact Porter-Duff straight-alpha source-over composite (zero dark halo at 0% opacity!).
    #[inline]
    fn blend_px(&mut self, x: i32, y: i32, src: [u8; 4]) {
        if x < 0 || y < 0 || x >= self.w || y >= self.h || src[3] == 0 {
            return;
        }
        let off = ((y * self.w + x) * 4) as usize;
        let sa = src[3] as u32;
        if sa == 255 {
            self.buf[off] = src[0];
            self.buf[off + 1] = src[1];
            self.buf[off + 2] = src[2];
            self.buf[off + 3] = 255;
            return;
        }
        let da = self.buf[off + 3] as u32;
        if da == 0 {
            self.buf[off] = src[0];
            self.buf[off + 1] = src[1];
            self.buf[off + 2] = src[2];
            self.buf[off + 3] = sa as u8;
            return;
        }
        let inv = 255 - sa;
        let da_w = (da * inv) / 255;
        let out_a = (sa + da_w).min(255);
        if out_a == 0 {
            return;
        }
        let dr = self.buf[off] as u32;
        let dg = self.buf[off + 1] as u32;
        let db = self.buf[off + 2] as u32;
        self.buf[off] = ((src[0] as u32 * sa + dr * da_w) / out_a).min(255) as u8;
        self.buf[off + 1] = ((src[1] as u32 * sa + dg * da_w) / out_a).min(255) as u8;
        self.buf[off + 2] = ((src[2] as u32 * sa + db * da_w) / out_a).min(255) as u8;
        self.buf[off + 3] = out_a as u8;
    }

    fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgba: [u8; 4]) {
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.w);
        let y1 = (y + h).min(self.h);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        for yy in y0..y1 {
            let row = (yy * self.w) as usize;
            for xx in x0..x1 {
                let off = (row + xx as usize) * 4;
                self.buf[off] = rgba[0];
                self.buf[off + 1] = rgba[1];
                self.buf[off + 2] = rgba[2];
                self.buf[off + 3] = rgba[3];
            }
        }
    }

    fn blend_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgba: [u8; 4]) {
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.w);
        let y1 = (y + h).min(self.h);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        for yy in y0..y1 {
            for xx in x0..x1 {
                self.blend_px(xx, yy, rgba);
            }
        }
    }

    fn measure_text(tier: FontTier, scale2: Sc, text: &str) -> i32 {
        let mut w = 0i32;
        for ch in text.chars() {
            let (g, _) = scale2.glyph(tier, ch);
            w += g.advance as i32;
        }
        w
    }

    /// Smooth-text coverage of a run at pen `(x, y)`, padded by `pad` px. `None` without ink.
    fn run_mask_a8(tier: FontTier, scale2: Sc, x: i32, y: i32, text: &str, pad: i32) -> Option<RunMask> {
        let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        let mut pen = x;
        for ch in text.chars() {
            let (g, _) = scale2.glyph_a8(tier, ch);
            if g.w > 0 && g.h > 0 {
                x0 = x0.min(pen + g.x_off as i32);
                y0 = y0.min(y + g.y_off as i32);
                x1 = x1.max(pen + g.x_off as i32 + g.w as i32);
                y1 = y1.max(y + g.y_off as i32 + g.h as i32);
            }
            pen += g.advance as i32;
        }
        if x0 >= x1 || y0 >= y1 {
            return None;
        }
        let (bx, by) = (x0 - pad, y0 - pad);
        let bw = (x1 - x0 + 2 * pad) as usize;
        let bh = (y1 - y0 + 2 * pad) as usize;
        let mut cov = vec![0u8; bw * bh];
        let mut pen = x;
        for ch in text.chars() {
            let (g, alpha) = scale2.glyph_a8(tier, ch);
            let (gw, gh) = (g.w as usize, g.h as usize);
            if gw > 0 && gh > 0 {
                let ox = (pen + g.x_off as i32 - bx) as usize;
                let oy = (y + g.y_off as i32 - by) as usize;
                for yy in 0..gh {
                    let src = &alpha[g.offset as usize + yy * gw..g.offset as usize + (yy + 1) * gw];
                    let dst = &mut cov[(oy + yy) * bw + ox..(oy + yy) * bw + ox + gw];
                    for (d, &a) in dst.iter_mut().zip(src) {
                        *d = (*d).max(a);
                    }
                }
            }
            pen += g.advance as i32;
        }
        Some(RunMask { x: bx, y: by, w: bw, h: bh, cov })
    }

    /// Source-over `rgba` through an 8-bit coverage mask (straight alpha).
    fn blend_mask(&mut self, m: &RunMask, cov: &[u8], rgba: [u8; 4]) {
        for row in 0..m.h {
            for col in 0..m.w {
                let a = cov[row * m.w + col];
                if a == 0 {
                    continue;
                }
                let (px, py) = (m.x + col as i32, m.y + row as i32);
                if px < 0 || py < 0 || px >= self.w || py >= self.h {
                    self.clipped += 1;
                    continue;
                }
                let sa = ((a as u32 * rgba[3] as u32 + 127) / 255) as u8;
                self.blend_px(px, py, [rgba[0], rgba[1], rgba[2], sa]);
            }
        }
    }

    fn draw_text(
        &mut self,
        tier: FontTier,
        scale2: Sc,
        x: i32,
        y: i32,
        text: &str,
        rgba: [u8; 4],
    ) -> i32 {
        if self.smooth {
            if let Some(m) = Self::run_mask_a8(tier, scale2, x, y, text, 0) {
                self.blend_mask(&m, &m.cov, rgba);
            }
            return x + Self::measure_text(tier, scale2, text);
        }
        self.draw_text_1bit(tier, scale2, x, y, text, rgba)
    }

    /// Classic 1-bit hard-pixel glyphs (Sharp text).
    fn draw_text_1bit(
        &mut self,
        tier: FontTier,
        scale2: Sc,
        mut x: i32,
        y: i32,
        text: &str,
        rgba: [u8; 4],
    ) -> i32 {
        for ch in text.chars() {
            let (g, bits) = scale2.glyph(tier, ch);
            let gw = g.w as i32;
            let gh = g.h as i32;
            if gw > 0 && gh > 0 {
                let row_bytes = (gw + 7) / 8;
                let base = g.offset as usize;
                let gx0 = x + g.x_off as i32;
                let gy0 = y + g.y_off as i32;
                for yy in 0..gh {
                    let rb = base + (yy * row_bytes) as usize;
                    for xx in 0..gw {
                        let byte = bits[rb + (xx / 8) as usize];
                        if (byte & (1u8 << (xx & 7))) != 0 {
                            self.put(gx0 + xx, gy0 + yy, rgba);
                        }
                    }
                }
            }
            x += g.advance as i32;
        }
        x
    }

    /// Crisp square (Chebyshev `max(|dx|,|dy|) <= r`, `r = round(t)`) dark outline silhouette
    /// behind `text`: strict 90° corners, no rounded octagon.
    ///
    /// A pixel is painted iff at least one OTHER ink pixel of the run lies within distance `r`
    /// (exactly the set the per-pixel `(2r+1)²` stamp produced). Computed with two separable
    /// running box counts over the run's ink mask: O(1) per pixel at any zoom.
    #[allow(clippy::too_many_arguments)]
    fn draw_text_outline_pass(
        &mut self,
        tier: FontTier,
        scale2: Sc,
        x: i32,
        y: i32,
        text: &str,
        outline: [u8; 4],
        s: Sc,
    ) -> i32 {
        let r = s.one();
        if self.smooth {
            // Soft outline: the run's coverage dilated by `r` (square, 90° corners), so curved
            // edges fade out instead of stair-stepping.
            if let Some(m) = Self::run_mask_a8(tier, scale2, x, y, text, r) {
                let dil = dilate_square(&m.cov, m.w, m.h, r as usize);
                self.blend_mask(&m, &dil, outline);
            }
            return x + Self::measure_text(tier, scale2, text);
        }
        // Ink bounding box of the run.
        let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        let mut pen = x;
        for ch in text.chars() {
            let (g, _) = scale2.glyph(tier, ch);
            if g.w > 0 && g.h > 0 {
                x0 = x0.min(pen + g.x_off as i32);
                y0 = y0.min(y + g.y_off as i32);
                x1 = x1.max(pen + g.x_off as i32 + g.w as i32);
                y1 = y1.max(y + g.y_off as i32 + g.h as i32);
            }
            pen += g.advance as i32;
        }
        if x0 >= x1 || y0 >= y1 {
            return pen;
        }
        // Mask covers the ink box grown by `r` on every side.
        let (bx, by) = (x0 - r, y0 - r);
        let bw = (x1 - x0 + 2 * r) as usize;
        let bh = (y1 - y0 + 2 * r) as usize;
        let mut ink = vec![0u16; bw * bh];
        let mut pen = x;
        for ch in text.chars() {
            let (g, bits) = scale2.glyph(tier, ch);
            let (gw, gh) = (g.w as usize, g.h as usize);
            if gw > 0 && gh > 0 {
                let row_bytes = gw.div_ceil(8);
                let ox = (pen + g.x_off as i32 - bx) as usize;
                let oy = (y + g.y_off as i32 - by) as usize;
                for yy in 0..gh {
                    let rb = g.offset as usize + yy * row_bytes;
                    for xx in 0..gw {
                        if bits[rb + xx / 8] & (1u8 << (xx & 7)) != 0 {
                            ink[(oy + yy) * bw + ox + xx] = 1;
                        }
                    }
                }
            }
            pen += g.advance as i32;
        }
        let ru = r as usize;
        // Horizontal window sums, then vertical window sums of those.
        let mut hs = vec![0u16; bw * bh];
        for row in 0..bh {
            let line = &ink[row * bw..(row + 1) * bw];
            let mut acc: u16 = line[..ru.min(bw)].iter().sum();
            for col in 0..bw {
                if col + ru < bw {
                    acc += line[col + ru];
                }
                hs[row * bw + col] = acc;
                if col >= ru {
                    acc -= line[col - ru];
                }
            }
        }
        for col in 0..bw {
            let mut acc: u16 = (0..ru.min(bh)).map(|row| hs[row * bw + col]).sum();
            for row in 0..bh {
                if row + ru < bh {
                    acc += hs[(row + ru) * bw + col];
                }
                if acc > ink[row * bw + col] {
                    self.put(bx + col as i32, by + row as i32, outline);
                }
                if row >= ru {
                    acc -= hs[(row - ru) * bw + col];
                }
            }
        }
        pen
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text_outlined(
        &mut self,
        tier: FontTier,
        scale2: Sc,
        x: i32,
        y: i32,
        text: &str,
        rgba: [u8; 4],
        s: Sc,
    ) -> i32 {
        self.draw_text_outline_pass(tier, scale2, x, y, text, MIN_OUTLINE, s);
        self.draw_text(tier, scale2, x, y, text, rgba)
    }

    /// Draw a right-aligned `Md` value paired with an adjacent unit (full-size `Md` for `%`/`°C`,
    /// or top-aligned superscript `Sm` for `MHz`/`W`/`GiB`/`FPS`/`ms`). Outlines both passes first
    /// so tight kerning never clips foreground edges.
    #[allow(clippy::too_many_arguments)]
    fn draw_val_unit_outlined(
        &mut self,
        scale2: Sc,
        val_right_x: i32,
        y: i32,
        val: &str,
        val_rgba: [u8; 4],
        unit: &str,
        unit_rgba: [u8; 4],
        superscript: bool,
        s: Sc,
    ) {
        let vw = Self::measure_text(FontTier::Md, scale2, val);
        let vx = val_right_x - vw;
        let (u_tier, ux, uy) = if superscript {
            let is_lower = unit.chars().all(|c| c.is_ascii_lowercase());
            (FontTier::Sm, val_right_x + 2 * s, y + scale2.superscript_dy(is_lower))
        } else {
            (FontTier::Md, val_right_x + s, y)
        };
        self.draw_text_outline_pass(FontTier::Md, scale2, vx, y, val, MIN_OUTLINE, s);
        if !unit.is_empty() {
            self.draw_text_outline_pass(u_tier, scale2, ux, uy, unit, MIN_OUTLINE, s);
        }
        self.draw_text(FontTier::Md, scale2, vx, y, val, val_rgba);
        if !unit.is_empty() {
            self.draw_text(u_tier, scale2, ux, uy, unit, unit_rgba);
        }
    }

    fn draw_card_frame(&mut self, s: Sc, pal: &ThemePalette, cfg: &HudConfig, recording: bool) {
        let w = self.w;
        let h = self.h;
        let bg = if pal.bg[3] == 0 { [0, 0, 0, 0] } else { pal.bg };
        self.fill_rect(0, 0, w, h, bg);
        if cfg.show_border && pal.bg[3] > 0 {
            self.blend_rect(0, 0, w, s.one(), pal.edge);
            self.blend_rect(0, h - s, w, s.one(), pal.edge);
            self.blend_rect(w - s, 0, s.one(), h, pal.edge);
            if !cfg.show_rail {
                self.blend_rect(0, 0, s.one(), h, pal.edge);
            }
        }
        if cfg.show_rail {
            let rail_col = if recording { [255, 58, 82, 255] } else { pal.rail };
            self.fill_rect(0, 0, 2 * s, h, rail_col);
        }
    }

    fn draw_nfua_logo(&mut self, x: i32, y: i32, s: Sc, accent: [u8; 4]) -> i32 {
        // Strict 90-degree sharp-corner 3x3 NFUA logo (rx = 0)
        let (sq, gap) = s.logo_cells();
        for r in 0..3 {
            for col in 0..3 {
                let px = if r == 1 && col == 1 {
                    accent
                } else {
                    [215, 224, 238, 255]
                };
                self.fill_rect(x + col * (sq + gap), y + r * (sq + gap), sq, sq, px);
            }
        }
        3 * sq + 2 * gap
    }

    fn draw_rec_pill(
        &mut self,
        right_x: i32,
        y: i32,
        s: Sc,
        scale2: Sc,
        elapsed: u32,
        total: u32,
    ) -> i32 {
        let rec_txt = format!("REC {:02}/{}s", elapsed, total);
        let tw = Self::measure_text(FontTier::Sm, scale2, &rec_txt);
        let pill_w = tw + 16 * s;
        let pill_h = 16 * s;
        let pill_x = right_x - pill_w;
        self.fill_rect(pill_x, y, pill_w, pill_h, [196, 24, 46, 242]);
        self.fill_rect(pill_x + 5 * s, y + 6 * s, 4 * s, 4 * s, [248, 250, 252, 255]);
        self.draw_text(
            FontTier::Sm,
            scale2,
            pill_x + 12 * s,
            y + 3 * s,
            &rec_txt,
            [248, 250, 252, 255],
        );
        pill_w
    }

    fn draw_toast(&mut self, s: Sc, scale2: Sc, pal: &ThemePalette, text: &str) {
        let th = 19 * s;
        let ty = self.h - th;
        if pal.bg[3] < 120 {
            self.fill_rect(0, ty, self.w, th, [8, 10, 15, 224]);
        }
        self.blend_rect(0, ty, self.w, s.one(), pal.rail);
        self.blend_rect(0, ty + s, self.w, th - s, [pal.rail[0], pal.rail[1], pal.rail[2], 34]);
        let x0 = 9 * s;
        self.draw_text(FontTier::Sm, scale2, x0, ty + 5 * s, text, pal.text);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_graph(
        &mut self,
        gx: i32,
        gy: i32,
        gw: i32,
        gh: i32,
        s: Sc,
        scale2: Sc,
        pal: &ThemePalette,
        cfg: &HudConfig,
        graph_ms: &[f32; GRAPH_SAMPLES],
        show_badge: bool,
    ) {
        // Plot strip: the card's own plate, or a faint dark strip on a transparent HUD so the
        // line reads over bright game scenes.
        let plate_a = ((82u32 * (cfg.opacity.min(100) as u32)) / 100) as u8;
        self.blend_rect(gx, gy, gw, gh, [0, 0, 0, plate_a.max(56)]);
        self.blend_rect(gx, gy + gh - s, gw, s.one(), pal.divider);

        let g = GraphGeom::new(gw, gh, s, cfg.graph_scale, graph_ms);

        // Dotted reference line: 144 Hz (6.94 ms) on the 16.7 ms scale, 60 Hz above it.
        let ref_ms = if g.ceil_ms > 20.0 { 16.67 } else { 6.94 };
        let ref_y = gy + g.abs_y(ref_ms).round() as i32;
        let mut rx = gx;
        while rx < gx + gw {
            self.blend_rect(rx, ref_y, (2 * s).min(gx + gw - rx), s.one(), [255, 255, 255, 26]);
            rx += 6 * s;
        }

        let cols = graph_columns(graph_ms, g.cols(gw));
        let (mid_col, spike_col) = graph_alert_colors(pal);
        let color = |sev: u8| match sev {
            2 => spike_col,
            1 => mid_col,
            _ => pal.graph_ok,
        };
        match cfg.graph_mode {
            GraphMode::Sparkline => {
                // Connected polyline through one point per column (worst frame of the column).
                let n = cols.len() as f32;
                let pts: Vec<Option<(f32, f32, u8)>> = cols
                    .iter()
                    .enumerate()
                    .map(|(i, &ms)| {
                        (ms > 0.01).then(|| {
                            let x = (i as f32 + 0.5) * gw as f32 / n;
                            (x, g.y(ms), g.severity(ms))
                        })
                    })
                    .collect();
                let lw = s.one() as f32;
                // Dark contrast halo first, then the line (coverage max-combined per pass, so
                // joints are never blended twice).
                let halo = stroke_polyline(&pts, gw, gh, lw + 2.0 * s.one() as f32, self.smooth);
                self.blend_cov(gx, gy, gw, gh, &halo.0, |_| [0, 0, 0, 150]);
                let line = stroke_polyline(&pts, gw, gh, lw, self.smooth);
                self.blend_cov(gx, gy, gw, gh, &line.0, |i| color(line.1[i]));
            }
            GraphMode::Bar => {
                let n = cols.len() as i32;
                for (i, &ms) in cols.iter().enumerate() {
                    if ms <= 0.01 {
                        continue;
                    }
                    let x0 = (i as i32 * gw) / n;
                    let x1 = ((i as i32 + 1) * gw) / n;
                    let top = g.y(ms).round() as i32;
                    let bot = gh - s;
                    let bw = (x1 - x0 - if x1 - x0 > 2 * s.one() { s.one() } else { 0 }).max(1);
                    self.fill_rect(gx + x0, gy + top.min(bot - 1), bw, (bot - top).max(1), color(g.severity(ms)));
                }
            }
        }

        if show_badge {
            let scale_lbl = g.label();
            let sw_lbl = Self::measure_text(FontTier::Sm, scale2, scale_lbl);
            if cfg.opacity == 0 {
                self.draw_text_outlined(
                    FontTier::Sm,
                    scale2,
                    gx + gw - sw_lbl - 3 * s,
                    gy + 2 * s,
                    scale_lbl,
                    MIN_WHITE,
                    s,
                );
            } else {
                self.draw_text(
                    FontTier::Sm,
                    scale2,
                    gx + gw - sw_lbl - 3 * s,
                    gy + 2 * s,
                    scale_lbl,
                    pal.muted,
                );
            }
        }
    }

    /// Source-over a `w`x`h` coverage mask at `(x, y)`; `col(i)` gives the colour of pixel `i`.
    fn blend_cov(&mut self, x: i32, y: i32, w: i32, h: i32, cov: &[u8], col: impl Fn(usize) -> [u8; 4]) {
        for row in 0..h {
            for c in 0..w {
                let i = (row * w + c) as usize;
                let a = cov[i];
                if a == 0 {
                    continue;
                }
                let rgba = col(i);
                let sa = ((a as u32 * rgba[3] as u32 + 127) / 255) as u8;
                self.blend_px(x + c, y + row, [rgba[0], rgba[1], rgba[2], sa]);
            }
        }
    }
}

/// Frametime graph scale: `0 ms` always sits on the bottom edge and the ceiling is a clean
/// fixed step, so steady frames draw a flat line near the bottom instead of auto-zoomed noise.
#[derive(Clone, Copy, Debug, PartialEq)]
struct GraphGeom {
    /// Top of the plot area in ms.
    ceil_ms: f32,
    /// Plot pixels per ms.
    ppm: f32,
    /// y (graph-local, f32 px) of `0 ms`.
    y0: f32,
    /// Median frametime of the window (the "steady" level) and its snapped y.
    median_ms: f32,
    median_y: f32,
}

/// `(uneven, stutter)` graph colours: the theme's amber / red, or its text colour where that
/// would hide in the line itself (Crimson Pro's red line, Amber Mono's amber one).
fn graph_alert_colors(pal: &ThemePalette) -> ([u8; 4], [u8; 4]) {
    let near = |a: [u8; 4], b: [u8; 4]| (0..3).map(|i| (a[i] as i32 - b[i] as i32).pow(2)).sum::<i32>() < 90 * 90;
    let pick = |c: [u8; 4]| if near(c, pal.graph_ok) { pal.text } else { c };
    (pick(pal.fps_mid), pick(pal.fps_low))
}

/// Auto ceilings: one 60 Hz frame, two, three, six.
const GRAPH_CEILINGS: [f32; 4] = [16.7, 33.3, 50.0, 100.0];

/// Clean auto ceiling for a window whose worst frame is `peak_ms`.
fn graph_ceiling(scale: GraphScale, peak_ms: f32) -> f32 {
    match scale {
        GraphScale::Ms16 => 16.7,
        GraphScale::Ms33 => 33.3,
        GraphScale::Auto => GRAPH_CEILINGS.iter().copied().find(|&c| peak_ms <= c + 0.05).unwrap_or(100.0),
    }
}

impl GraphGeom {
    fn new(_gw: i32, gh: i32, s: Sc, scale: GraphScale, graph_ms: &[f32; GRAPH_SAMPLES]) -> Self {
        let mut vals: Vec<f32> = graph_ms.iter().copied().filter(|v| v.is_finite() && *v > 0.01).collect();
        let peak = vals.iter().copied().fold(0.0f32, f32::max);
        let ceil_ms = graph_ceiling(scale, peak);
        // Plot area: 2 logical px above the bottom divider, 2 below the top edge.
        let y0 = (gh - 2 * s) as f32;
        let ppm = ((gh - 4 * s).max(1) as f32) / ceil_ms;
        let median_ms = if vals.is_empty() {
            0.0
        } else {
            let mid = vals.len() / 2;
            vals.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
            vals[mid]
        };
        let median_y = (y0 - median_ms.min(ceil_ms) * ppm).round();
        Self { ceil_ms, ppm, y0, median_ms, median_y }
    }

    /// Exact y of `ms` on the axis (reference lines).
    fn abs_y(&self, ms: f32) -> f32 {
        self.y0 - ms.clamp(0.0, self.ceil_ms) * self.ppm
    }

    /// Plotted y of a sample: the steady level sits on one whole pixel row and anything within
    /// half a pixel of it stays on that row (sub-pixel jitter never wobbles the flat line);
    /// real deviations move by their true distance.
    fn y(&self, ms: f32) -> f32 {
        let top = self.abs_y(self.ceil_ms);
        let dev = (self.median_ms - ms.clamp(0.0, self.ceil_ms)) * self.ppm;
        let dev = if dev.abs() < 0.5 { 0.0 } else { dev };
        (self.median_y + dev).clamp(top, self.y0)
    }

    /// 0 steady, 1 uneven, 2 stutter — relative to the window's own steady level, so a locked
    /// 60 FPS game is not painted red and a 2 ms hitch at 300 FPS is.
    fn severity(&self, ms: f32) -> u8 {
        let m = self.median_ms;
        if ms > m + (0.5 * m).max(2.0) {
            2
        } else if ms > m + (0.25 * m).max(1.0) {
            1
        } else {
            0
        }
    }

    /// One point / bar per sample when the graph is wide enough, else one per pixel column.
    fn cols(&self, gw: i32) -> usize {
        (gw.max(1) as usize).min(GRAPH_SAMPLES)
    }

    fn label(&self) -> &'static str {
        if self.ceil_ms > 60.0 {
            "100ms"
        } else if self.ceil_ms > 40.0 {
            "50ms"
        } else if self.ceil_ms > 20.0 {
            "33ms"
        } else {
            "16ms"
        }
    }
}

/// `n` columns of the graph, each the WORST (largest) frametime of its sample bucket, so a
/// single-frame hitch is never averaged or skipped away. Empty samples (`0`) stay empty.
fn graph_columns(graph_ms: &[f32; GRAPH_SAMPLES], n: usize) -> Vec<f32> {
    let n = n.clamp(1, GRAPH_SAMPLES);
    (0..n)
        .map(|j| {
            let lo = j * GRAPH_SAMPLES / n;
            let hi = ((j + 1) * GRAPH_SAMPLES / n).max(lo + 1);
            graph_ms[lo..hi].iter().copied().filter(|v| v.is_finite()).fold(0.0f32, f32::max)
        })
        .collect()
}

/// Rasterize a polyline (`None` breaks it) of width `lw` into a `w`x`h` coverage mask plus the
/// severity of the segment that painted each pixel. Sharp: a pixel is in iff its centre lies
/// within `lw / 2` of the line (constant hard thickness). Smooth: box-filtered coverage.
fn stroke_polyline(pts: &[Option<(f32, f32, u8)>], w: i32, h: i32, lw: f32, smooth: bool) -> (Vec<u8>, Vec<u8>) {
    let (wu, hu) = (w.max(0) as usize, h.max(0) as usize);
    let mut cov = vec![0u8; wu * hu];
    let mut sev = vec![0u8; wu * hu];
    let half = lw / 2.0;
    // A flat run with an odd width sits on a pixel centre, an even one on a pixel edge: both
    // fill whole rows exactly.
    let yo = if (lw.round() as i32) % 2 == 1 { 0.5 } else { 0.0 };
    let mut seg = |a: (f32, f32, u8), b: (f32, f32, u8)| {
        let (ax, ay, bx, by) = (a.0, a.1 + yo, b.0, b.1 + yo);
        let sv = a.2.max(b.2);
        let x0 = ((ax.min(bx) - half - 1.0).floor() as i32).max(0);
        let x1 = ((ax.max(bx) + half + 1.0).ceil() as i32).min(w);
        let y0 = ((ay.min(by) - half - 1.0).floor() as i32).max(0);
        let y1 = ((ay.max(by) + half + 1.0).ceil() as i32).min(h);
        let (dx, dy) = (bx - ax, by - ay);
        let len2 = dx * dx + dy * dy;
        for py in y0..y1 {
            for px in x0..x1 {
                let (cx, cy) = (px as f32 + 0.5, py as f32 + 0.5);
                let t = if len2 > 0.0 { (((cx - ax) * dx + (cy - ay) * dy) / len2).clamp(0.0, 1.0) } else { 0.0 };
                let (qx, qy) = (ax + t * dx - cx, ay + t * dy - cy);
                let d = (qx * qx + qy * qy).sqrt();
                let c = if smooth {
                    ((half + 0.5 - d).clamp(0.0, 1.0) * 255.0).round() as u8
                } else if d <= half {
                    255
                } else {
                    0
                };
                let i = py as usize * wu + px as usize;
                if c > 0 && (c > cov[i] || (c == cov[i] && sv > sev[i])) {
                    cov[i] = c;
                    sev[i] = sv;
                }
            }
        }
    };
    let mut prev: Option<(f32, f32, u8)> = None;
    for p in pts {
        match (*p, prev) {
            (Some(b), Some(a)) => seg(a, b),
            (Some(b), None) => seg(b, b),
            _ => {}
        }
        prev = *p;
    }
    (cov, sev)
}

/// Graph samples for one HUD repaint from the live frame-time window (`dts`, oldest first, ns).
///
/// Covers the last [`GRAPH_SAMPLES`] frames, or more when that is shorter than `min_span_ns`
/// (one or two HUD refresh intervals): at 1000 FPS and 4 Hz, 120 frames are only 120 ms, and a
/// hitch between two repaints would never be drawn. Longer windows are max-pooled into the
/// [`GRAPH_SAMPLES`] slots in order, so every frame reaches the graph and no hitch is lost.
pub fn graph_samples(dts: &[u64], min_span_ns: u64) -> [f32; GRAPH_SAMPLES] {
    let mut out = [0.0f32; GRAPH_SAMPLES];
    let mut n = 0usize;
    let mut span = 0u64;
    for &d in dts.iter().rev() {
        if n >= GRAPH_SAMPLES && span >= min_span_ns {
            break;
        }
        n += 1;
        span = span.saturating_add(d);
    }
    let src = &dts[dts.len() - n..];
    let ms = |d: u64| ((d as f64 / 1e6) as f32).min(100.0);
    if n <= GRAPH_SAMPLES {
        for (dst, &d) in out[GRAPH_SAMPLES - n..].iter_mut().zip(src) {
            *dst = ms(d);
        }
    } else {
        for (j, slot) in out.iter_mut().enumerate() {
            let lo = j * n / GRAPH_SAMPLES;
            let hi = ((j + 1) * n / GRAPH_SAMPLES).max(lo + 1);
            *slot = src[lo..hi].iter().map(|&d| ms(d)).fold(0.0, f32::max);
        }
    }
    out
}

fn fps_color(fps: f32, pal: &ThemePalette) -> [u8; 4] {
    let fps = finite_pos(fps);
    if fps >= 140.0 {
        pal.fps_good
    } else if fps >= 60.0 {
        pal.fps_mid
    } else {
        pal.fps_low
    }
}

/// Shown instead of the CPU watt value when the layer cannot read CPU power
/// (`HudSnapshot::cpu_watts` is NaN, e.g. RAPL `energy_uj` is root-only and no zenpower hwmon).
const CPU_POWER_NA: &str = "n/a";

/// CPU power slot is drawn: a real reading (> 0.1 W) or an explicit "unavailable" (NaN).
/// `0.0` (not sampled yet) keeps the slot hidden as before.
fn cpu_power_shown(cfg: &HudConfig, snap: &HudSnapshot) -> bool {
    cfg.show_cpu_power && (snap.cpu_watts.is_nan() || snap.cpu_watts > 0.1)
}

fn horiz_has_gpu(cfg: &HudConfig) -> bool {
    cfg.show_gpu_temp || cfg.show_gpu_load || cfg.show_gpu_power || cfg.show_gpu_clock
}

fn horiz_has_cpu(cfg: &HudConfig) -> bool {
    cfg.show_cpu_temp || cfg.show_cpu_load || cfg.show_cpu_clock
}

/// Compute exact pixel `(width, height)` for the active preset + enabled metrics + toast.
fn measure_at(cfg: &HudConfig, snap: &HudSnapshot, scale2: Sc) -> (u32, u32) {
    let s = scale2;
    let has_toast = cfg.show_bench_toast && !snap.toast_text.is_empty();
    let toast_h = if has_toast { 20 * s } else { 0 };
    let toast_w = if has_toast {
        Canvas::measure_text(FontTier::Sm, scale2, &snap.toast_text) + 22 * s
    } else {
        0
    };

    match cfg.preset {
        HudPreset::Minimal => {
            let mut x = 10 * s;
            let show_fps = cfg.show_fps || !cfg.show_frametime;
            if show_fps {
                let fps_txt = format!("{:.0}", finite_pos(snap.fps));
                x += Canvas::measure_text(FontTier::Md, scale2, &fps_txt)
                    + 3 * s
                    + Canvas::measure_text(FontTier::Sm, scale2, "FPS")
                    + 8 * s;
            }
            if cfg.show_frametime {
                let ft_txt = format!("{:.1} ms", finite_pos(snap.ft_ms));
                x += 2 * s + Canvas::measure_text(FontTier::Md, scale2, &ft_txt) + 8 * s;
            }
            if cfg.fps_limit > 0 {
                let cap_txt = format!("CAP {}", cfg.fps_limit);
                x += Canvas::measure_text(FontTier::Sm, scale2, &cap_txt) + 14 * s;
            }
            if snap.recording {
                let rec_txt = format!("REC {:02}/{}s", snap.rec_elapsed_s, snap.rec_total_s);
                x += Canvas::measure_text(FontTier::Sm, scale2, &rec_txt) + 22 * s;
            } else if cfg.show_brand {
                x += 18 * s;
            }
            x += 8 * s;
            let w = x.max(toast_w).clamp(112 * s, 520 * s);
            (w as u32, ((32 * s) + toast_h) as u32)
        }
        HudPreset::Minimalist => measure_minimalist_size(cfg, snap, s, scale2, toast_w, toast_h),
        HudPreset::Horizontal => {
            let mut x = 10 * s;
            let mut any = false;
            let add_sep = |x: &mut i32, any: &mut bool| {
                if *any {
                    *x += 7 * s;
                }
                *any = true;
            };
            if cfg.show_fps {
                add_sep(&mut x, &mut any);
                let fps_txt = format!("{:.0}", finite_pos(snap.fps));
                x += Canvas::measure_text(FontTier::Md, scale2, &fps_txt)
                    + 3 * s
                    + Canvas::measure_text(FontTier::Sm, scale2, "FPS")
                    + 6 * s;
            }
            if cfg.show_frametime {
                add_sep(&mut x, &mut any);
                let ft = format!("{:.1}ms", finite_pos(snap.ft_ms));
                x += Canvas::measure_text(FontTier::Md, scale2, &ft) + 6 * s;
            }
            if cfg.show_lows {
                add_sep(&mut x, &mut any);
                x += Canvas::measure_text(FontTier::Sm, scale2, "1% ")
                    + Canvas::measure_text(FontTier::Md, scale2, &format!("{:.0}", finite_pos(snap.low_1_fps)))
                    + 6 * s
                    + Canvas::measure_text(FontTier::Sm, scale2, "0.1% ")
                    + Canvas::measure_text(FontTier::Md, scale2, &format!("{:.0}", finite_pos(snap.low_01_fps)))
                    + 6 * s;
            }
            if cfg.show_graph {
                add_sep(&mut x, &mut any);
                x += 60 * s + 7 * s;
            }
            if horiz_has_gpu(cfg) {
                add_sep(&mut x, &mut any);
                x += Canvas::measure_text(FontTier::Sm, scale2, "GPU ");
                if cfg.show_gpu_temp {
                    x += Canvas::measure_text(FontTier::Md, scale2, &format!("{}° ", snap.gpu_temp));
                }
                if cfg.show_gpu_load {
                    x += Canvas::measure_text(FontTier::Md, scale2, &format!("{}% ", snap.gpu_load));
                }
                if cfg.show_gpu_clock && !cfg.show_gpu_power {
                    x += Canvas::measure_text(FontTier::Md, scale2, &format!("{}M ", snap.gpu_mhz));
                }
                if cfg.show_gpu_power {
                    x += Canvas::measure_text(FontTier::Md, scale2, &format!("{:.0}W", finite_pos(snap.gpu_watts)));
                }
                x += 6 * s;
            }
            if horiz_has_cpu(cfg) {
                add_sep(&mut x, &mut any);
                x += Canvas::measure_text(FontTier::Sm, scale2, "CPU ");
                if cfg.show_cpu_temp {
                    x += Canvas::measure_text(FontTier::Md, scale2, &format!("{}° ", snap.cpu_temp));
                }
                if cfg.show_cpu_load {
                    x += Canvas::measure_text(FontTier::Md, scale2, &format!("{}% ", snap.cpu_load));
                }
                if cfg.show_cpu_clock {
                    x += Canvas::measure_text(FontTier::Md, scale2, &format!("{:.2}G", (snap.cpu_mhz as f32) / 1000.0));
                }
                x += 6 * s;
            }
            if cfg.show_ram {
                add_sep(&mut x, &mut any);
                x += Canvas::measure_text(FontTier::Sm, scale2, "RAM ")
                    + Canvas::measure_text(FontTier::Md, scale2, &format!("{:.1}G", finite_pos(snap.ram_used_gib)))
                    + 6 * s;
            }
            if cfg.show_scheduler && !snap.scheduler.is_empty() {
                add_sep(&mut x, &mut any);
                let sch: String = snap.scheduler.chars().take(14).collect();
                x += Canvas::measure_text(FontTier::Sm, scale2, &sch) + 6 * s;
            }
            if cfg.fps_limit > 0 {
                let cap = format!("CAP {}", cfg.fps_limit);
                x += Canvas::measure_text(FontTier::Sm, scale2, &cap) + 8 * s;
            }
            if snap.recording {
                let rec_txt = format!("REC {:02}/{}s", snap.rec_elapsed_s, snap.rec_total_s);
                x += Canvas::measure_text(FontTier::Sm, scale2, &rec_txt) + 22 * s;
            } else if cfg.show_brand {
                x += 18 * s;
            }
            x += 8 * s;
            let w = x.max(toast_w).clamp(200 * s, 1400 * s);
            (w as u32, ((30 * s) + toast_h) as u32)
        }
        HudPreset::Compact | HudPreset::Esports | HudPreset::Full => {
            let w = 296 * s;
            let mut y = 7 * s;
            let mut has_upper = false;

            if cfg.show_fps || cfg.show_frametime || snap.recording || cfg.show_brand {
                y += scale2.line_h(FontTier::Lg) + 5 * s;
                has_upper = true;
            }
            if cfg.show_lows {
                if has_upper {
                    y += 6 * s;
                }
                y += scale2.line_h(FontTier::Md) + 5 * s;
                has_upper = true;
            }
            if cfg.show_graph {
                y += 36 * s + 6 * s;
                has_upper = true;
            }

            let hw_rows = (cfg.has_gpu_row() as i32)
                + (cfg.has_gpu_extra_row() as i32)
                + (cfg.has_cpu_row() as i32)
                + (cfg.has_mem_row() as i32);
            if hw_rows > 0 {
                if has_upper && !cfg.show_graph {
                    y += 5 * s;
                }
                y += hw_rows * (scale2.line_h(FontTier::Md) + 5 * s);
            }

            if cfg.has_footer_row() {
                y += 4 * s + scale2.line_h(FontTier::Sm) + 6 * s;
            } else {
                y += 3 * s;
            }

            y += toast_h;
            (w as u32, y.max(36 * s) as u32)
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Scale + live zoom contract (shared by the Vulkan layer and the settings preview)
// ---------------------------------------------------------------------------------------------

/// Native glyph-atlas levels (permille): the shipped 1x / 2x plus the generated zoom atlases.
pub const ATLAS_LEVELS: [u32; 8] = crate::font_atlas::ATLAS_LEVELS;

/// Atlas levels that the GPU also replicates 2x (on-screen 4000 / 5000 / 6000).
const REP2_LEVELS: [u32; 3] = [2000, 2500, 3000];

/// Physical HUD scale: a native glyph-atlas level rendered into the texture, then an exact
/// integer pixel replication `rep` done by the GPU quad (nearest sampling of whole texels:
/// zero blur, zero re-upload when only `rep` changes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HudScale {
    /// Atlas scale in permille (one of [`ATLAS_LEVELS`]).
    atlas_milli: u32,
    /// Integer GPU pixel replication (1 or 2).
    rep: u32,
}

impl HudScale {
    pub const X1: Self = Self { atlas_milli: 1000, rep: 1 };
    pub const X2: Self = Self { atlas_milli: 2000, rep: 1 };

    pub fn from_scale2(scale2: bool) -> Self {
        if scale2 {
            Self::X2
        } else {
            Self::X1
        }
    }

    /// Every scale the renderer can produce, smallest first: 1000 1250 1500 1750 2000 2500
    /// 3000 3500 (native atlases) then 4000 5000 6000 (2000/2500/3000 atlas, GPU `rep` 2).
    pub fn ladder() -> Vec<Self> {
        let mut v: Vec<Self> = ATLAS_LEVELS.iter().map(|&a| Self { atlas_milli: a, rep: 1 }).collect();
        v.extend(REP2_LEVELS.iter().map(|&a| Self { atlas_milli: a, rep: 2 }));
        v.sort_by_key(|s| s.total_milli());
        v
    }

    /// Largest crisp scale not above `total_milli` (never below 1x).
    pub fn for_total(total_milli: u32) -> Self {
        Self::ladder()
            .into_iter()
            .rfind(|s| s.total_milli() <= total_milli.max(1000))
            .unwrap_or(Self::X1)
    }

    /// Base scale in permille before zoom:
    /// - explicit `1x` / `2x` -> 1000 / 2000;
    /// - `Auto` -> the larger of the resolution rule (2000 on a >= 2560-wide or >= 1440-tall
    ///   swapchain) and the desktop scale snapped DOWN to an atlas level (125% -> 1250 …), the
    ///   latter only for windows at least [`crate::config::HIDPI_MIN_WINDOW_W`] wide (or unknown
    ///   width), so a tiny launcher on a 200% desktop stays 1x.
    pub fn base_milli(cfg: &HudConfig, sw: u32, sh: u32) -> u32 {
        match cfg.scale_mode {
            ScaleMode::X1 => 1000,
            ScaleMode::X2 => 2000,
            ScaleMode::Auto => {
                let res = if sw >= 2560 || sh >= 1440 { 2000 } else { 1000 };
                let dpi = if sw == 0 || sw >= crate::config::HIDPI_MIN_WINDOW_W {
                    let want = cfg.desktop_scale.saturating_mul(10);
                    ATLAS_LEVELS.iter().copied().filter(|&l| l <= want).max().unwrap_or(1000)
                } else {
                    1000
                };
                res.max(dpi)
            }
        }
    }

    /// Base scale times `cfg.zoom_pct`, mapped to the largest ladder entry not above the
    /// product. Every 1000/2000 base x zoom step lands exactly on a ladder entry; fractional
    /// bases (e.g. 1750 x 175% = 3062) round DOWN to the nearest crisp entry (3000).
    pub fn resolve(cfg: &HudConfig, sw: u32, sh: u32) -> Self {
        let base = Self::base_milli(cfg, sw, sh);
        Self::for_total(base * crate::config::snap_zoom(cfg.zoom_pct) / 100)
    }

    /// Next smaller scale on the ladder (`None` at 1x).
    pub fn step_down(self) -> Option<Self> {
        Self::ladder().into_iter().rfind(|s| s.total_milli() < self.total_milli())
    }

    /// Atlas-level scale used inside the texture (`2x` atlas -> 2000).
    pub fn atlas_milli(self) -> u32 {
        self.atlas_milli
    }

    /// Uses the 2x (or larger) glyph atlas (legacy `scale2` meaning).
    pub fn atlas2(self) -> bool {
        self.atlas_milli >= 2000
    }

    pub fn rep(self) -> u32 {
        self.rep
    }

    /// On-screen scale in permille, replication included.
    pub fn total_milli(self) -> u32 {
        self.atlas_milli * self.rep
    }

    /// Logical px -> physical on-screen px (offsets / margins), edge-rounded.
    pub fn offset_px(self, logical: i32) -> i32 {
        ((logical as i64 * self.total_milli() as i64 + 500) / 1000) as i32
    }

    fn sc(self) -> Sc {
        Sc::new(self.atlas_milli)
    }
}

/// What the layer uploads: the scale actually used (after fitting) and the texture size.
#[derive(Clone, Debug, PartialEq)]
pub struct HudPlan {
    pub scale: HudScale,
    /// Texture content size (before `rep` replication).
    pub w: u32,
    pub h: u32,
    /// Config actually rendered (Horizontal may be compacted to fit narrow swapchains).
    /// Render-only: never persist it or feed it to the limiter.
    pub cfg: HudConfig,
}

/// Horizontal groups dropped (in this order) to fit a narrow swapchain before the scale is
/// stepped down. FPS and frametime are never dropped; the CAP badge stays (it is the cap).
const HORIZONTAL_DROP_ORDER: [fn(&mut HudConfig) -> bool; 12] = [
    |c| std::mem::replace(&mut c.show_scheduler, false),
    |c| std::mem::replace(&mut c.show_brand, false),
    |c| std::mem::replace(&mut c.show_ram, false),
    |c| std::mem::replace(&mut c.show_cpu_clock, false),
    |c| std::mem::replace(&mut c.show_graph, false),
    |c| std::mem::replace(&mut c.show_gpu_power, false),
    |c| std::mem::replace(&mut c.show_gpu_clock, false),
    |c| std::mem::replace(&mut c.show_lows, false),
    |c| std::mem::replace(&mut c.show_cpu_load, false),
    |c| std::mem::replace(&mut c.show_gpu_load, false),
    |c| std::mem::replace(&mut c.show_cpu_temp, false),
    |c| std::mem::replace(&mut c.show_gpu_temp, false),
];

fn plan_fits(sc: HudScale, w: u32, h: u32, cfg: &HudConfig, sw: u32, sh: u32) -> bool {
    sw == 0
        || sh == 0
        || ((w * sc.rep()) as i64 + sc.offset_px(cfg.offset_x) as i64 <= sw as i64
            && (h * sc.rep()) as i64 + sc.offset_px(cfg.offset_y) as i64 <= sh as i64)
}

/// Pick the rendered scale/config for a `sw`x`sh` swapchain: the requested zoom; a Horizontal
/// bar that is too wide first drops optional groups ([`HORIZONTAL_DROP_ORDER`]); if it still
/// does not fit (or for any other preset) the scale steps down until the HUD plus its offsets
/// fits. `sw == 0` (unknown) never shrinks.
pub fn plan_hud(cfg: &HudConfig, snap: &HudSnapshot, sw: u32, sh: u32) -> HudPlan {
    let mut sc = HudScale::resolve(cfg, sw, sh);
    loop {
        let mut c = cfg.clone();
        let (mut w, mut h) = measure_hud_scaled(&c, snap, sc);
        if c.preset == HudPreset::Horizontal {
            for drop in HORIZONTAL_DROP_ORDER {
                if plan_fits(sc, w, h, &c, sw, sh) {
                    break;
                }
                if drop(&mut c) {
                    (w, h) = measure_hud_scaled(&c, snap, sc);
                }
            }
        }
        if plan_fits(sc, w, h, &c, sw, sh) {
            return HudPlan { scale: sc, w, h, cfg: c };
        }
        match sc.step_down() {
            Some(smaller) => sc = smaller,
            None => return HudPlan { scale: sc, w, h, cfg: c },
        }
    }
}

/// Texture-content size of the HUD at `sc` (before replication).
pub fn measure_hud_scaled(cfg: &HudConfig, snap: &HudSnapshot, sc: HudScale) -> (u32, u32) {
    measure_at(cfg, snap, sc.sc())
}

/// Rasterize at `sc` into `dst` (`w * h * 4`, `(w, h) = measure_hud_scaled`).
pub fn render_hud_scaled(dst: &mut [u8], sc: HudScale, snap: &HudSnapshot, cfg: &HudConfig) {
    render_at(dst, sc.sc(), snap, cfg);
}

/// Legacy 1x/2x size (`scale2` = 2x atlas). Same as [`measure_hud_scaled`] at `X1`/`X2`.
pub fn measure_hud_size(cfg: &HudConfig, snap: &HudSnapshot, scale2: bool) -> (u32, u32) {
    measure_hud_scaled(cfg, snap, HudScale::from_scale2(scale2))
}

/// Legacy signature using default Esports config (kept for tests & callers).
pub fn render_hud(dst: &mut [u8], scale2: bool, snap: &HudSnapshot) {
    let cfg = HudConfig::default();
    render_hud_with_config(dst, scale2, snap, &cfg);
}

/// Rasterize the configured NFUA HUD into `dst` (`w * h * 4` RGBA8 where `(w, h) = measure_hud_size`).
pub fn render_hud_with_config(dst: &mut [u8], scale2: bool, snap: &HudSnapshot, cfg: &HudConfig) {
    render_hud_scaled(dst, HudScale::from_scale2(scale2), snap, cfg);
}

/// Returns the number of glyph / outline pixels that fell outside the canvas (0 = nothing
/// clipped).
fn render_at(dst: &mut [u8], scale2: Sc, snap: &HudSnapshot, cfg: &HudConfig) -> u32 {
    let (wu, hu) = measure_at(cfg, snap, scale2);
    let w = wu as i32;
    let h = hu as i32;
    debug_assert_eq!(dst.len(), (wu * hu * 4) as usize);

    let s = scale2;
    let pal = cfg.theme.palette(cfg.opacity);
    let mut c = Canvas { buf: dst, w, h, clipped: 0, smooth: cfg.text_smooth };
    c.draw_card_frame(s, &pal, cfg, snap.recording);

    match cfg.preset {
        HudPreset::Minimal => render_minimal(&mut c, s, scale2, snap, cfg, &pal),
        HudPreset::Minimalist => render_minimalist(&mut c, s, scale2, snap, cfg, &pal),
        HudPreset::Horizontal => render_horizontal(&mut c, s, scale2, snap, cfg, &pal),
        HudPreset::Compact | HudPreset::Esports | HudPreset::Full => {
            render_card(&mut c, s, scale2, snap, cfg, &pal)
        }
    }

    if cfg.show_bench_toast && !snap.toast_text.is_empty() {
        c.draw_toast(s, scale2, &pal, &snap.toast_text);
    }
    c.clipped
}

fn render_minimal(
    c: &mut Canvas<'_>,
    s: Sc,
    scale2: Sc,
    snap: &HudSnapshot,
    cfg: &HudConfig,
    pal: &ThemePalette,
) {
    let mut x = 10 * s;
    let pr = c.w - 9 * s;
    let y_md = 9 * s;
    let y_sm = 11 * s;

    if cfg.show_fps || !cfg.show_frametime {
        let fps_txt = format!("{:.0}", finite_pos(snap.fps));
        x = c.draw_text(FontTier::Md, scale2, x, y_md, &fps_txt, fps_color(snap.fps, pal));
        x = c.draw_text(FontTier::Sm, scale2, x + 3 * s, y_sm, "FPS", pal.muted) + 8 * s;
    }
    if cfg.show_frametime {
        c.blend_rect(x - 4 * s, 8 * s, s.one(), 16 * s, pal.divider);
        let ft_txt = format!("{:.1} ms", finite_pos(snap.ft_ms));
        x = c.draw_text(FontTier::Md, scale2, x + 2 * s, y_md, &ft_txt, pal.text) + 8 * s;
    }
    if cfg.fps_limit > 0 {
        let cap_txt = format!("CAP {}", cfg.fps_limit);
        let cw = Canvas::measure_text(FontTier::Sm, scale2, &cap_txt);
        c.blend_rect(x, 9 * s, cw + 8 * s, 14 * s, [pal.rail[0], pal.rail[1], pal.rail[2], 36]);
        c.draw_text(FontTier::Sm, scale2, x + 4 * s, y_sm, &cap_txt, pal.rail);
    }

    if snap.recording {
        c.draw_rec_pill(pr, 8 * s, s, scale2, snap.rec_elapsed_s, snap.rec_total_s);
    } else if cfg.show_brand {
        let lw = s.logo_w();
        c.draw_nfua_logo(pr - lw, 10 * s, s, pal.rail);
    }
}

fn render_horizontal(
    c: &mut Canvas<'_>,
    s: Sc,
    scale2: Sc,
    snap: &HudSnapshot,
    cfg: &HudConfig,
    pal: &ThemePalette,
) {
    let mut x = 10 * s;
    let pr = c.w - 9 * s;
    let y_md = 8 * s;
    let y_sm = 10 * s;

    let sep = |c: &mut Canvas<'_>, x: &mut i32| {
        c.blend_rect(*x, 7 * s, s.one(), 16 * s, pal.divider);
        *x += 7 * s;
    };

    let mut any = false;
    if cfg.show_fps {
        let fps_txt = format!("{:.0}", finite_pos(snap.fps));
        x = c.draw_text(FontTier::Md, scale2, x, y_md, &fps_txt, fps_color(snap.fps, pal));
        x = c.draw_text(FontTier::Sm, scale2, x + 3 * s, y_sm, "FPS", pal.muted) + 6 * s;
        any = true;
    }
    if cfg.show_frametime {
        if any {
            sep(c, &mut x);
        }
        x = c.draw_text(
            FontTier::Md,
            scale2,
            x,
            y_md,
            &format!("{:.1}ms", finite_pos(snap.ft_ms)),
            pal.text,
        ) + 6 * s;
        any = true;
    }
    if cfg.show_lows {
        if any {
            sep(c, &mut x);
        }
        x = c.draw_text(FontTier::Sm, scale2, x, y_sm, "1% ", pal.muted);
        x = c.draw_text(FontTier::Md, scale2, x, y_md, &format!("{:.0}", finite_pos(snap.low_1_fps)), pal.text)
            + 6 * s;
        x = c.draw_text(FontTier::Sm, scale2, x, y_sm, "0.1% ", pal.muted);
        x = c.draw_text(
            FontTier::Md,
            scale2,
            x,
            y_md,
            &format!("{:.0}", finite_pos(snap.low_01_fps)),
            pal.text,
        ) + 6 * s;
        any = true;
    }
    if cfg.show_graph {
        if any {
            sep(c, &mut x);
        }
        let gw = 60 * s;
        c.draw_graph(x, 5 * s, gw, 20 * s, s, scale2, pal, cfg, &snap.graph_ms, false);
        x += gw + 7 * s;
        any = true;
    }
    if horiz_has_gpu(cfg) {
        if any {
            sep(c, &mut x);
        }
        x = c.draw_text(FontTier::Sm, scale2, x, y_sm, "GPU ", pal.gpu);
        if cfg.show_gpu_temp {
            x = c.draw_text(FontTier::Md, scale2, x, y_md, &format!("{}° ", snap.gpu_temp), pal.text);
        }
        if cfg.show_gpu_load {
            x = c.draw_text(FontTier::Md, scale2, x, y_md, &format!("{}% ", snap.gpu_load), pal.muted);
        }
        if cfg.show_gpu_clock && !cfg.show_gpu_power {
            x = c.draw_text(FontTier::Md, scale2, x, y_md, &format!("{}M ", snap.gpu_mhz), pal.text);
        }
        if cfg.show_gpu_power {
            x = c.draw_text(
                FontTier::Md,
                scale2,
                x,
                y_md,
                &format!("{:.0}W", finite_pos(snap.gpu_watts)),
                pal.gpu,
            );
        }
        x += 6 * s;
        any = true;
    }
    if horiz_has_cpu(cfg) {
        if any {
            sep(c, &mut x);
        }
        x = c.draw_text(FontTier::Sm, scale2, x, y_sm, "CPU ", pal.cpu);
        if cfg.show_cpu_temp {
            x = c.draw_text(FontTier::Md, scale2, x, y_md, &format!("{}° ", snap.cpu_temp), pal.text);
        }
        if cfg.show_cpu_load {
            x = c.draw_text(FontTier::Md, scale2, x, y_md, &format!("{}% ", snap.cpu_load), pal.muted);
        }
        if cfg.show_cpu_clock {
            x = c.draw_text(
                FontTier::Md,
                scale2,
                x,
                y_md,
                &format!("{:.2}G", (snap.cpu_mhz as f32) / 1000.0),
                pal.text,
            );
        }
        x += 6 * s;
        any = true;
    }
    if cfg.show_ram {
        if any {
            sep(c, &mut x);
        }
        x = c.draw_text(FontTier::Sm, scale2, x, y_sm, "RAM ", pal.ram);
        x = c.draw_text(
            FontTier::Md,
            scale2,
            x,
            y_md,
            &format!("{:.1}G", finite_pos(snap.ram_used_gib)),
            pal.text,
        ) + 6 * s;
        any = true;
    }
    if cfg.show_scheduler && !snap.scheduler.is_empty() {
        if any {
            sep(c, &mut x);
        }
        let sch: String = snap.scheduler.chars().take(14).collect();
        x = c.draw_text(FontTier::Sm, scale2, x, y_sm, &sch, pal.sys) + 6 * s;
    }
    if cfg.fps_limit > 0 {
        let cap = format!("CAP {}", cfg.fps_limit);
        c.draw_text(FontTier::Sm, scale2, x, y_sm, &cap, pal.rail);
    }

    if snap.recording {
        c.draw_rec_pill(pr, 7 * s, s, scale2, snap.rec_elapsed_s, snap.rec_total_s);
    } else if cfg.show_brand {
        c.draw_nfua_logo(pr - s.logo_w(), 9 * s, s, pal.rail);
    }
}

fn render_card(
    c: &mut Canvas<'_>,
    s: Sc,
    scale2: Sc,
    snap: &HudSnapshot,
    cfg: &HudConfig,
    pal: &ThemePalette,
) {
    let px = 11 * s;
    let pr = c.w - 10 * s;
    let mut y = 7 * s;
    let mut has_upper = false;

    // SECTION 1: Hero FPS + stacked FPS / frametime + NFUA 3x3 sharp logo or REC pill
    if cfg.show_fps || cfg.show_frametime || snap.recording || cfg.show_brand {
        let top_y = y;
        let mut x_meta = px;
        if cfg.show_fps {
            let fps_num = format!("{:.0}", finite_pos(snap.fps));
            let x_after = c.draw_text(FontTier::Lg, scale2, px, top_y, &fps_num, fps_color(snap.fps, pal));
            x_meta = x_after + 6 * s;
            c.draw_text(FontTier::Sm, scale2, x_meta, top_y + 2 * s, "FPS", pal.muted);
        }
        if cfg.show_frametime {
            let ft_txt = format!("{:.1} ms", finite_pos(snap.ft_ms));
            let fy = if cfg.show_fps { top_y + 13 * s } else { top_y + 7 * s };
            c.draw_text(FontTier::Md, scale2, x_meta, fy, &ft_txt, pal.text);
        }

        if snap.recording {
            c.draw_rec_pill(pr, top_y + 4 * s, s, scale2, snap.rec_elapsed_s, snap.rec_total_s);
        } else if cfg.show_brand {
            let logo_w = s.logo_w();
            let lx = pr - logo_w;
            let ly = top_y + 5 * s;
            c.draw_nfua_logo(lx, ly, s, pal.rail);
            let nw = Canvas::measure_text(FontTier::Sm, scale2, "NFUA");
            c.draw_text(FontTier::Sm, scale2, lx - nw - 5 * s, ly + s, "NFUA", pal.muted);
        }

        y += scale2.line_h(FontTier::Lg) + 5 * s;
        has_upper = true;
    }

    // SECTION 2: 1% Low & 0.1% Low inline metric bar
    if cfg.show_lows {
        if has_upper {
            c.blend_rect(px, y, pr - px, s.one(), pal.divider);
            y += 6 * s;
        }
        let x1 = c.draw_text(FontTier::Sm, scale2, px, y + 2 * s, "1% LOW ", pal.muted);
        c.draw_text(FontTier::Md, scale2, x1, y, &format!("{:.0}", finite_pos(snap.low_1_fps)), pal.text);

        let mid_x = px + 124 * s;
        let x2 = c.draw_text(FontTier::Sm, scale2, mid_x, y + 2 * s, "0.1% LOW ", pal.muted);
        c.draw_text(FontTier::Md, scale2, x2, y, &format!("{:.0}", finite_pos(snap.low_01_fps)), pal.text);

        y += scale2.line_h(FontTier::Md) + 5 * s;
        has_upper = true;
    }

    // SECTION 3: Frametime Sparkline or Bar Graph
    if cfg.show_graph {
        let gh = 36 * s;
        c.draw_graph(px, y, pr - px, gh, s, scale2, pal, cfg, &snap.graph_ms, true);
        y += gh + 6 * s;
        has_upper = true;
    }

    // SECTION 4: Clean Hardware Telemetry Grid (GPU / GPU Extra / CPU / RAM+VRAM)
    let hw_rows = (cfg.has_gpu_row() as i32)
        + (cfg.has_gpu_extra_row() as i32)
        + (cfg.has_cpu_row() as i32)
        + (cfg.has_mem_row() as i32);
    if hw_rows > 0 && has_upper && !cfg.show_graph {
        c.blend_rect(px, y, pr - px, s.one(), pal.divider);
        y += 5 * s;
    }

    let tag_w = 32 * s;
    let tag_h = 13 * s;
    let row_step = scale2.line_h(FontTier::Md) + 5 * s;

    if cfg.has_gpu_row() {
        c.blend_rect(px, y + s, tag_w, tag_h, [pal.gpu[0], pal.gpu[1], pal.gpu[2], 36]);
        c.draw_text(FontTier::Sm, scale2, px + 5 * s, y + 2 * s, "GPU", pal.gpu);
        if cfg.show_gpu_temp {
            c.draw_text(FontTier::Md, scale2, px + 38 * s, y, &format!("{:>2}°C", snap.gpu_temp), pal.text);
        }
        if cfg.show_gpu_load {
            c.draw_text(FontTier::Md, scale2, px + 80 * s, y, &format!("{:>3}%", snap.gpu_load), pal.muted);
        }
        if cfg.show_gpu_clock {
            c.draw_text(FontTier::Md, scale2, px + 124 * s, y, &format!("{:>4} MHz", snap.gpu_mhz), pal.text);
        }
        if cfg.show_gpu_power {
            let w_txt = format!("{:>3.0}W", snap.gpu_watts);
            let ww = Canvas::measure_text(FontTier::Md, scale2, &w_txt);
            c.draw_text(FontTier::Md, scale2, pr - ww, y, &w_txt, pal.gpu);
        }
        y += row_step;
    }

    if cfg.has_gpu_extra_row() {
        c.blend_rect(px, y + s, tag_w, tag_h, [pal.gpu[0], pal.gpu[1], pal.gpu[2], 24]);
        c.draw_text(FontTier::Sm, scale2, px + 5 * s, y + 2 * s, "MEM", pal.muted);
        let mut x = px + 38 * s;
        if cfg.show_gpu_mem_clock {
            x = c.draw_text(
                FontTier::Md,
                scale2,
                x,
                y,
                &format!("{} MHz", snap.gpu_mem_mhz),
                pal.text,
            ) + 12 * s;
        }
        if cfg.show_gpu_fan {
            c.draw_text(FontTier::Md, scale2, x, y, &format!("FAN {}%", snap.gpu_fan_pct), pal.muted);
        }
        if cfg.show_gpu_vram && !cfg.has_mem_row() {
            let vr_txt = if snap.gpu_vram_total_gib > 0.5 {
                format!("{:.1}/{:.0}G", snap.gpu_vram_gib, snap.gpu_vram_total_gib)
            } else {
                format!("{:.1}G", snap.gpu_vram_gib)
            };
            let vrw = Canvas::measure_text(FontTier::Md, scale2, &vr_txt);
            c.draw_text(FontTier::Md, scale2, pr - vrw, y, &vr_txt, pal.gpu);
        }
        y += row_step;
    }

    if cfg.has_cpu_row() {
        c.blend_rect(px, y + s, tag_w, tag_h, [pal.cpu[0], pal.cpu[1], pal.cpu[2], 38]);
        c.draw_text(FontTier::Sm, scale2, px + 5 * s, y + 2 * s, "CPU", pal.cpu);
        if cfg.show_cpu_temp {
            c.draw_text(FontTier::Md, scale2, px + 38 * s, y, &format!("{:>2}°C", snap.cpu_temp), pal.text);
        }
        if cfg.show_cpu_load {
            c.draw_text(FontTier::Md, scale2, px + 80 * s, y, &format!("{:>3}%", snap.cpu_load), pal.muted);
        }
        if cfg.show_cpu_clock {
            c.draw_text(FontTier::Md, scale2, px + 124 * s, y, &format!("{:>4} MHz", snap.cpu_mhz), pal.text);
        }
        // Right slot: CPU Watts if enabled, else VRAM if VRAM is enabled and not shown on MEM/RAM rows
        if cpu_power_shown(cfg, snap) {
            let cw_txt = if snap.cpu_watts.is_nan() {
                CPU_POWER_NA.to_string()
            } else {
                format!("{:>3.0}W", snap.cpu_watts)
            };
            let cww = Canvas::measure_text(FontTier::Md, scale2, &cw_txt);
            c.draw_text(FontTier::Md, scale2, pr - cww, y, &cw_txt, pal.cpu);
        } else if cfg.show_gpu_vram && !cfg.has_gpu_extra_row() && !cfg.has_mem_row() {
            let vr_txt = format!("{:.1}G", snap.gpu_vram_gib);
            let vrw = Canvas::measure_text(FontTier::Md, scale2, &vr_txt);
            c.draw_text(FontTier::Md, scale2, pr - vrw, y, &vr_txt, pal.cpu);
        }
        y += row_step;
    }

    if cfg.has_mem_row() {
        c.blend_rect(px, y + s, tag_w, tag_h, [pal.ram[0], pal.ram[1], pal.ram[2], 34]);
        c.draw_text(FontTier::Sm, scale2, px + 5 * s, y + 2 * s, "RAM", pal.ram);
        if cfg.show_ram {
            let ram_txt = if snap.ram_total_gib > 0.5 {
                format!("{:.1} / {:.0} GB", snap.ram_used_gib, snap.ram_total_gib)
            } else {
                format!("{:.1} GB", snap.ram_used_gib)
            };
            c.draw_text(FontTier::Md, scale2, px + 38 * s, y, &ram_txt, pal.text);
        }
        if cfg.show_gpu_vram {
            let vr_txt = if snap.gpu_vram_total_gib > 0.5 {
                format!("VRAM {:.1}/{:.0}G", snap.gpu_vram_gib, snap.gpu_vram_total_gib)
            } else {
                format!("VRAM {:.1}G", snap.gpu_vram_gib)
            };
            let vrw = Canvas::measure_text(FontTier::Md, scale2, &vr_txt);
            c.draw_text(FontTier::Md, scale2, pr - vrw, y, &vr_txt, pal.gpu);
        }
        y += row_step;
    }

    // SECTION 5: Sleek System Footer (reserve right-side width first so long scheduler never collides!)
    if cfg.has_footer_row() {
        c.blend_rect(px, y, pr - px, s.one(), pal.divider);
        y += 4 * s;

        let mut rx = pr;
        if cfg.show_clock && !snap.clock_hm.is_empty() {
            let cw = Canvas::measure_text(FontTier::Sm, scale2, &snap.clock_hm);
            rx -= cw;
            c.draw_text(FontTier::Sm, scale2, rx, y, &snap.clock_hm, pal.text);
            rx -= 8 * s;
        }
        if cfg.show_resolution && !snap.resolution.is_empty() {
            let rw = Canvas::measure_text(FontTier::Sm, scale2, &snap.resolution);
            rx -= rw;
            c.draw_text(FontTier::Sm, scale2, rx, y, &snap.resolution, pal.muted);
            rx -= 6 * s;
        }

        let mut lx = px;
        let cap_reserve = if cfg.fps_limit > 0 {
            Canvas::measure_text(FontTier::Sm, scale2, &format!("CAP {}", cfg.fps_limit)) + 14 * s
        } else {
            0
        };
        if cfg.show_scheduler && !snap.scheduler.is_empty() {
            let max_sch_w = (rx - lx - cap_reserve).max(36 * s);
            let mut sch = String::new();
            for ch in snap.scheduler.chars() {
                sch.push(ch);
                if Canvas::measure_text(FontTier::Sm, scale2, &sch) > max_sch_w {
                    sch.pop();
                    break;
                }
            }
            if !sch.is_empty() {
                lx = c.draw_text(FontTier::Sm, scale2, lx, y, &sch, pal.sys) + 8 * s;
            }
        }
        if cfg.fps_limit > 0 {
            let cap_txt = format!("CAP {}", cfg.fps_limit);
            let cw = Canvas::measure_text(FontTier::Sm, scale2, &cap_txt);
            if lx + cw + 6 * s <= rx + 4 * s {
                c.blend_rect(lx, y - s, cw + 6 * s, 12 * s, [pal.rail[0], pal.rail[1], pal.rail[2], 36]);
                c.draw_text(FontTier::Sm, scale2, lx + 3 * s, y, &cap_txt, pal.rail);
            }
        }
    }
}

struct MinimalistFlags {
    gpu_r1: bool,
    gpu_r2: bool,
    gpu_extra: bool,
    cpu_r1: bool,
    cpu_r2: bool,
    vram: bool,
    ram: bool,
    api_fps: bool,
    lows: bool,
    sys_extra: bool,
    ft_footer: bool,
    graph: bool,
}

fn minimalist_flags(cfg: &HudConfig, snap: &HudSnapshot) -> MinimalistFlags {
    MinimalistFlags {
        gpu_r1: cfg.show_gpu_load || cfg.show_gpu_temp,
        gpu_r2: cfg.show_gpu_clock || cfg.show_gpu_power,
        gpu_extra: cfg.show_gpu_mem_clock || cfg.show_gpu_fan,
        cpu_r1: cfg.show_cpu_load || cfg.show_cpu_temp,
        cpu_r2: cfg.show_cpu_clock || cpu_power_shown(cfg, snap),
        vram: cfg.show_gpu_vram,
        ram: cfg.show_ram,
        api_fps: cfg.show_fps || cfg.show_frametime,
        lows: cfg.show_lows,
        sys_extra: cfg.has_footer_row() || snap.recording,
        ft_footer: cfg.show_frametime || cfg.show_graph,
        graph: cfg.show_graph,
    }
}

fn minimalist_ft_minmax(snap: &HudSnapshot) -> (f32, f32) {
    let lo = finite_pos(snap.min_ft_ms);
    let hi = finite_pos(snap.max_ft_ms);
    if lo > 0.01 && hi >= lo {
        return (lo, hi);
    }
    let mut g_min = f32::INFINITY;
    let mut g_max = 0.0f32;
    for &v in &snap.graph_ms {
        if v.is_finite() && v > 0.01 {
            if v < g_min {
                g_min = v;
            }
            if v > g_max {
                g_max = v;
            }
        }
    }
    if g_min.is_finite() && g_max > 0.01 {
        (g_min, g_max)
    } else {
        let cur = finite_pos(snap.ft_ms);
        (cur, cur)
    }
}

fn measure_minimalist_size(
    cfg: &HudConfig,
    snap: &HudSnapshot,
    s: Sc,
    scale2: Sc,
    toast_w: i32,
    toast_h: i32,
) -> (u32, u32) {
    let f = minimalist_flags(cfg, snap);
    let px = 6 * s;
    let row_step = 14 * s;
    let main_rows = (f.gpu_r1 as i32)
        + (f.gpu_r2 as i32)
        + (f.gpu_extra as i32)
        + (f.cpu_r1 as i32)
        + (f.cpu_r2 as i32)
        + (f.vram as i32)
        + (f.ram as i32)
        + (f.api_fps as i32)
        + if f.lows { 3 } else { 0 };

    let mut y = 5 * s;
    y += main_rows * row_step;

    if f.sys_extra {
        if main_rows > 0 {
            y += 2 * s;
        }
        y += if snap.recording { 18 * s } else { 13 * s };
    }

    if f.ft_footer {
        if main_rows > 0 || f.sys_extra {
            y += 4 * s;
        }
        y += 13 * s;
    }

    if f.graph {
        y += 3 * s + 30 * s;
    }

    y += 5 * s + toast_h;

    let mut w = 224 * s;
    if f.ft_footer {
        let (min_ms, max_ms) = minimalist_ft_minmax(snap);
        let right_txt = format!("min: {:.1}ms, max: {:.1}ms", min_ms, max_ms);
        let ft_w = px
            + Canvas::measure_text(FontTier::Sm, scale2, "Frametime")
            + 14 * s
            + Canvas::measure_text(FontTier::Sm, scale2, &right_txt)
            + px;
        w = w.max(ft_w);
    }
    w = w.max(toast_w);
    (w as u32, y.max(28 * s) as u32)
}

fn render_minimalist(
    c: &mut Canvas<'_>,
    s: Sc,
    scale2: Sc,
    snap: &HudSnapshot,
    cfg: &HudConfig,
    pal: &ThemePalette,
) {
    let f = minimalist_flags(cfg, snap);
    let ink = minimalist_ink(cfg.theme, pal);
    let px = 6 * s;
    let pr = c.w - 6 * s;
    let col1_val_right = px + 104 * s;
    let col2_val_right = px + 188 * s;
    let row_step = 14 * s;
    let mut y = 5 * s;
    let mut drew_above = false;

    // GPU Row 1: GPU | XX% | XX°C
    if f.gpu_r1 {
        c.draw_text_outlined(FontTier::Md, scale2, px, y, "GPU", ink.gpu, s);
        if cfg.show_gpu_load {
            let v = format!("{}", snap.gpu_load);
            c.draw_val_unit_outlined(scale2, col1_val_right, y, &v, ink.value, "%", ink.value, false, s);
        }
        if cfg.show_gpu_temp {
            let v = format!("{}", snap.gpu_temp);
            c.draw_val_unit_outlined(scale2, col2_val_right, y, &v, ink.value, "°C", ink.value, false, s);
        }
        y += row_step;
        drew_above = true;
    }

    // GPU Row 2: (blank or GPU) | XXXX MHz | XX.X W
    if f.gpu_r2 {
        if !f.gpu_r1 {
            c.draw_text_outlined(FontTier::Md, scale2, px, y, "GPU", ink.gpu, s);
        }
        if cfg.show_gpu_clock {
            let v = format!("{}", snap.gpu_mhz);
            c.draw_val_unit_outlined(scale2, col1_val_right, y, &v, ink.value, "MHz", ink.value, true, s);
        }
        if cfg.show_gpu_power {
            let v = format!("{:.1}", finite_pos(snap.gpu_watts));
            c.draw_val_unit_outlined(scale2, col2_val_right, y, &v, ink.value, "W", ink.value, true, s);
        }
        y += row_step;
        drew_above = true;
    }

    // Optional GPU Extra Row: MEM clock / FAN %
    if f.gpu_extra {
        let lbl = if cfg.show_gpu_mem_clock { "MEM" } else { "FAN" };
        c.draw_text_outlined(FontTier::Md, scale2, px, y, lbl, ink.gpu, s);
        if cfg.show_gpu_mem_clock {
            let v = format!("{}", snap.gpu_mem_mhz);
            c.draw_val_unit_outlined(scale2, col1_val_right, y, &v, ink.value, "MHz", ink.value, true, s);
        }
        if cfg.show_gpu_fan {
            let v = format!("{}", snap.gpu_fan_pct);
            c.draw_val_unit_outlined(scale2, col2_val_right, y, &v, ink.value, "%", ink.value, false, s);
        }
        y += row_step;
        drew_above = true;
    }

    // CPU Row 1: CPU | XX% | XX°C
    if f.cpu_r1 {
        c.draw_text_outlined(FontTier::Md, scale2, px, y, "CPU", ink.cpu, s);
        if cfg.show_cpu_load {
            let v = format!("{}", snap.cpu_load);
            c.draw_val_unit_outlined(scale2, col1_val_right, y, &v, ink.value, "%", ink.value, false, s);
        }
        if cfg.show_cpu_temp {
            let v = format!("{}", snap.cpu_temp);
            c.draw_val_unit_outlined(scale2, col2_val_right, y, &v, ink.value, "°C", ink.value, false, s);
        }
        y += row_step;
        drew_above = true;
    }

    // CPU Row 2: (blank or CPU) | XXXX MHz | (optional XX.X W)
    if f.cpu_r2 {
        if !f.cpu_r1 {
            c.draw_text_outlined(FontTier::Md, scale2, px, y, "CPU", ink.cpu, s);
        }
        if cfg.show_cpu_clock {
            let v = format!("{}", snap.cpu_mhz);
            c.draw_val_unit_outlined(scale2, col1_val_right, y, &v, ink.value, "MHz", ink.value, true, s);
        }
        if cpu_power_shown(cfg, snap) {
            if snap.cpu_watts.is_nan() {
                c.draw_val_unit_outlined(scale2, col2_val_right, y, CPU_POWER_NA, ink.value, "", ink.value, false, s);
            } else {
                let v = format!("{:.1}", finite_pos(snap.cpu_watts));
                c.draw_val_unit_outlined(scale2, col2_val_right, y, &v, ink.value, "W", ink.value, true, s);
            }
        }
        y += row_step;
        drew_above = true;
    }

    // VRAM Row: VRAM | X.X GiB
    if f.vram {
        c.draw_text_outlined(FontTier::Md, scale2, px, y, "VRAM", ink.vram, s);
        let v = format!("{:.1}", finite_pos(snap.gpu_vram_gib));
        c.draw_val_unit_outlined(scale2, col1_val_right, y, &v, ink.value, "GiB", ink.value, true, s);
        y += row_step;
        drew_above = true;
    }

    // RAM Row: RAM | XX.X GiB
    if f.ram {
        c.draw_text_outlined(FontTier::Md, scale2, px, y, "RAM", ink.ram, s);
        let v = format!("{:.1}", finite_pos(snap.ram_used_gib));
        c.draw_val_unit_outlined(scale2, col1_val_right, y, &v, ink.value, "GiB", ink.value, true, s);
        y += row_step;
        drew_above = true;
    }

    // API / FPS Row: VULKAN (or VKD3D/GL) | XX FPS (amber value + white superscript) | XX.X ms
    if f.api_fps {
        let api_raw = snap.api_name.trim();
        let api_lbl: String = if api_raw.is_empty() {
            "VULKAN".into()
        } else {
            api_raw.chars().take(6).collect()
        };
        c.draw_text_outlined(FontTier::Md, scale2, px, y, &api_lbl, ink.accent, s);
        if cfg.show_fps {
            let v = format!("{:.0}", finite_pos(snap.fps));
            c.draw_val_unit_outlined(scale2, col1_val_right, y, &v, ink.fps, "FPS", ink.value, true, s);
        }
        if cfg.show_frametime {
            let v = format!("{:.1}", finite_pos(snap.ft_ms));
            c.draw_val_unit_outlined(scale2, col2_val_right, y, &v, ink.value, "ms", ink.value, true, s);
        }
        y += row_step;
        drew_above = true;
    }

    // AVG / 1% / 0.1% Rows
    if f.lows {
        let avg_fps = {
            let a = finite_pos(snap.avg_fps);
            if a > 0.01 { a } else { finite_pos(snap.fps) }
        };
        c.draw_text_outlined(FontTier::Md, scale2, px, y, "AVG", ink.accent, s);
        let v_avg = format!("{:.0}", avg_fps);
        c.draw_val_unit_outlined(scale2, col1_val_right, y, &v_avg, ink.value, "FPS", ink.value, true, s);
        y += row_step;

        c.draw_text_outlined(FontTier::Md, scale2, px, y, "1%", ink.accent, s);
        let v_1 = format!("{:.0}", finite_pos(snap.low_1_fps));
        c.draw_val_unit_outlined(scale2, col1_val_right, y, &v_1, ink.value, "FPS", ink.value, true, s);
        y += row_step;

        c.draw_text_outlined(FontTier::Md, scale2, px, y, "0.1%", ink.accent, s);
        let v_01 = format!("{:.0}", finite_pos(snap.low_01_fps));
        c.draw_val_unit_outlined(scale2, col1_val_right, y, &v_01, ink.value, "FPS", ink.value, true, s);
        y += row_step;
        drew_above = true;
    }

    // Optional System / Cap / REC status line (only shown when explicitly toggled or recording)
    if f.sys_extra {
        if drew_above {
            y += 2 * s;
        }
        let mut lx = px;
        let mut rx = pr;
        if snap.recording {
            let pw = c.draw_rec_pill(rx, y, s, scale2, snap.rec_elapsed_s, snap.rec_total_s);
            rx -= pw + 6 * s;
        }
        let ty = if snap.recording { y + 2 * s } else { y };
        if cfg.show_clock && !snap.clock_hm.is_empty() {
            let cw = Canvas::measure_text(FontTier::Sm, scale2, &snap.clock_hm);
            rx -= cw;
            c.draw_text_outlined(FontTier::Sm, scale2, rx, ty, &snap.clock_hm, ink.value, s);
            rx -= 6 * s;
        }
        if cfg.show_resolution && !snap.resolution.is_empty() {
            let rw = Canvas::measure_text(FontTier::Sm, scale2, &snap.resolution);
            if lx + rw < rx {
                rx -= rw;
                c.draw_text_outlined(FontTier::Sm, scale2, rx, ty, &snap.resolution, ink.value, s);
                rx -= 6 * s;
            }
        }
        if cfg.show_scheduler && !snap.scheduler.is_empty() {
            let sch: String = snap.scheduler.chars().take(12).collect();
            let sw = Canvas::measure_text(FontTier::Sm, scale2, &sch);
            if lx + sw <= rx {
                lx = c.draw_text_outlined(FontTier::Sm, scale2, lx, ty, &sch, ink.sched, s) + 6 * s;
            }
        }
        if cfg.fps_limit > 0 {
            let cap_txt = format!("CAP {}", cfg.fps_limit);
            let cw = Canvas::measure_text(FontTier::Sm, scale2, &cap_txt);
            if lx + cw <= rx {
                c.draw_text_outlined(FontTier::Sm, scale2, lx, ty, &cap_txt, ink.accent, s);
            }
        }
        y += if snap.recording { 18 * s } else { 13 * s };
        drew_above = true;
    }

    // Frametime Footer: amber "Frametime" on left, white "min: X.Xms, max: XX.Xms" on right
    if f.ft_footer {
        if drew_above {
            y += 4 * s;
        }
        let (min_ms, max_ms) = minimalist_ft_minmax(snap);
        let right_txt = format!("min: {:.1}ms, max: {:.1}ms", min_ms, max_ms);
        let rw = Canvas::measure_text(FontTier::Sm, scale2, &right_txt);
        c.draw_text_outlined(FontTier::Sm, scale2, px, y, "Frametime", ink.accent, s);
        c.draw_text_outlined(FontTier::Sm, scale2, (pr - rw).max(px + 60 * s), y, &right_txt, ink.value, s);
        y += 13 * s;
    }

    // Optional Frametime Graph right below the footer
    if f.graph {
        y += 3 * s;
        c.draw_graph(px, y, pr - px, 30 * s, s, scale2, pal, cfg, &snap.graph_ms, true);
    }
}

#[cfg(test)]
mod golden {
    use super::*;
    use crate::config::{GraphMode, GraphScale};

    pub fn fnv(buf: &[u8], w: u32, h: u32) -> u64 {
        let mut x: u64 = 0xcbf2_9ce4_8422_2325;
        for b in w.to_le_bytes().iter().chain(h.to_le_bytes().iter()).chain(buf.iter()) {
            x ^= *b as u64;
            x = x.wrapping_mul(0x0100_0000_01b3);
        }
        x
    }

    /// Fully populated snapshot; `variant 1` adds REC, a toast and a low FPS.
    pub fn snap(variant: u32) -> HudSnapshot {
        let mut s = HudSnapshot {
            fps: 350.2,
            avg_fps: 342.0,
            ft_ms: 2.86,
            min_ft_ms: 2.1,
            max_ft_ms: 13.5,
            low_1_fps: 168.4,
            low_01_fps: 138.4,
            api_name: "DXVK".into(),
            gpu_temp: 53,
            gpu_load: 92,
            gpu_mhz: 2794,
            gpu_mem_mhz: 10501,
            gpu_watts: 127.0,
            gpu_vram_gib: 4.1,
            gpu_vram_total_gib: 12.0,
            gpu_fan_pct: 48,
            cpu_temp: 67,
            cpu_load: 42,
            cpu_mhz: 4684,
            cpu_watts: 112.0,
            ram_used_gib: 14.2,
            ram_total_gib: 64.0,
            scheduler: "nfua-sched".into(),
            resolution: "3840x2160".into(),
            clock_hm: "08:30".into(),
            ..HudSnapshot::default()
        };
        for (i, g) in s.graph_ms.iter_mut().enumerate() {
            *g = 2.5 + ((i * 37) % 11) as f32 * 0.4;
        }
        s.graph_ms[100] = 9.2;
        s.graph_ms[110] = 13.5;
        if variant == 1 {
            s.recording = true;
            s.rec_elapsed_s = 12;
            s.rec_total_s = 60;
            s.toast_text = "AVG 340  1% 168  0.1% 138  MAX 8.7ms".into();
            s.fps = 58.0;
            s.ft_ms = 17.2;
        }
        s
    }

    /// Preset config; variants exercise themes, bar graph, cap badge, footer and extra rows.
    pub fn cfg(preset: HudPreset, variant: u32) -> HudConfig {
        let mut c = HudConfig::default();
        c.apply_preset(preset);
        // The golden hashes pin the classic 1-bit look; Smooth text has its own tests.
        c.text_smooth = false;
        if preset == HudPreset::Minimalist {
            c.theme = HudTheme::ClassicMulti;
        }
        if variant == 1 {
            c.theme = HudTheme::StealthGlass;
            c.graph_mode = GraphMode::Bar;
            c.graph_scale = GraphScale::Ms16;
            c.fps_limit = 144;
            c.show_gpu_fan = true;
            c.show_ram = true;
        }
        if variant == 2 {
            c.theme = HudTheme::AmberMono;
            c.opacity = 40;
            c.show_resolution = true;
            c.show_clock = true;
        }
        c
    }

    /// `(preset, variant, scale2, hash)` of the legacy 1x/2x renderer output.
    pub fn legacy_hashes() -> Vec<(HudPreset, u32, bool, u64)> {
        let mut v = Vec::new();
        for p in HudPreset::ALL {
            for variant in 0..3u32 {
                for s2 in [false, true] {
                    let c = cfg(p, variant);
                    let sn = snap(variant % 2);
                    let (w, h) = measure_hud_size(&c, &sn, s2);
                    let mut buf = vec![0u8; (w * h * 4) as usize];
                    render_hud_with_config(&mut buf, s2, &sn, &c);
                    v.push((p, variant, s2, fnv(&buf, w, h)));
                }
            }
        }
        v
    }

    /// Captured from the v4 renderer (commit b952125) before the fractional-zoom refactor.
    /// Minimal, Compact and the Classic Multi Minimalist rows are unchanged since then; the
    /// rows with a frametime graph (Horizontal, Esports, Full) and the themed Minimalist rows
    /// were re-pinned when the graph became zero-anchored and peak-preserving and Minimalist
    /// started to follow the colour theme.
    const GOLDEN: [(HudPreset, u32, bool, u64); 36] = [
        (HudPreset::Minimal, 0, false, 0x454693cbcaf0a3da),
        (HudPreset::Minimal, 0, true, 0xc0adbd639b639aeb),
        (HudPreset::Minimal, 1, false, 0x9a3cffbbe8c93704),
        (HudPreset::Minimal, 1, true, 0x23b2726063d4a027),
        (HudPreset::Minimal, 2, false, 0x374ca98958ceb817),
        (HudPreset::Minimal, 2, true, 0x554a3bbcbe768cb8),
        (HudPreset::Minimalist, 0, false, 0x4f32ba696c6eb6aa),
        (HudPreset::Minimalist, 0, true, 0x6aa319d5a9588209),
        (HudPreset::Minimalist, 1, false, 0x4266deeb02b44644),
        (HudPreset::Minimalist, 1, true, 0x9d8f3c922f8bf951),
        (HudPreset::Minimalist, 2, false, 0x429d620c5fef842c),
        (HudPreset::Minimalist, 2, true, 0x204cb74e9ca75a24),
        (HudPreset::Horizontal, 0, false, 0x2f075a418b6b7b4c),
        (HudPreset::Horizontal, 0, true, 0xde7624ff73575d75),
        (HudPreset::Horizontal, 1, false, 0x1c674ea4a31d20ce),
        (HudPreset::Horizontal, 1, true, 0xba31e0028bfd9667),
        (HudPreset::Horizontal, 2, false, 0xcf2fdc5a33c66d7e),
        (HudPreset::Horizontal, 2, true, 0x4331e902b0bafd68),
        (HudPreset::Compact, 0, false, 0xe21eb04ddc8567b5),
        (HudPreset::Compact, 0, true, 0x22c5ea786c81f18e),
        (HudPreset::Compact, 1, false, 0xb9dd3d05b5388731),
        (HudPreset::Compact, 1, true, 0x8af7060b032c4c99),
        (HudPreset::Compact, 2, false, 0x94e8259147352c9d),
        (HudPreset::Compact, 2, true, 0x71815657da13fb3f),
        (HudPreset::Esports, 0, false, 0x82d57a51a74387ec),
        (HudPreset::Esports, 0, true, 0xf293da18db06e213),
        (HudPreset::Esports, 1, false, 0x59b78c84e188eedc),
        (HudPreset::Esports, 1, true, 0x7bdf1553c1cedde6),
        (HudPreset::Esports, 2, false, 0x8ca478c5840510b5),
        (HudPreset::Esports, 2, true, 0xeeb90a3ead21c30d),
        (HudPreset::Full, 0, false, 0xa8df921b6068f748),
        (HudPreset::Full, 0, true, 0x87763714869e64cc),
        (HudPreset::Full, 1, false, 0x7a23eb77e525eaa4),
        (HudPreset::Full, 1, true, 0xa94f91d835a4bc09),
        (HudPreset::Full, 2, false, 0x0c0acee5b03691a6),
        (HudPreset::Full, 2, true, 0xf848572804664649),
    ];

    /// `cargo test -p nfua-hud-rs print_golden -- --ignored --nocapture` prints the table.
    #[test]
    #[ignore]
    fn print_golden() {
        for (p, v, s2, h) in legacy_hashes() {
            let old = GOLDEN.iter().find(|g| g.0 == p && g.1 == v && g.2 == s2).map(|g| g.3);
            let tag = if old == Some(h) { "" } else { "  // changed" };
            println!("        (HudPreset::{p:?}, {v}, {s2}, {h:#018x}),{tag}");
        }
    }

    #[test]
    fn superscript_rule_reproduces_shipped_offsets() {
        assert_eq!((Sc::new(1000).superscript_dy(true), Sc::new(1000).superscript_dy(false)), (-2, -1));
        assert_eq!((Sc::new(2000).superscript_dy(true), Sc::new(2000).superscript_dy(false)), (-2, 1));
    }

    #[test]
    fn legacy_1x_2x_output_is_byte_identical() {
        let got = legacy_hashes();
        assert_eq!(got.len(), GOLDEN.len());
        for (g, want) in got.iter().zip(GOLDEN.iter()) {
            assert_eq!(g, want, "renderer output changed for {:?} variant {} scale2={}", g.0, g.1, g.2);
        }
        // The scaled API at X1 / X2 is the same renderer.
        for (p, v, s2, h) in GOLDEN {
            let c = cfg(p, v);
            let sn = snap(v % 2);
            let sc = HudScale::from_scale2(s2);
            let (w, hh) = measure_hud_scaled(&c, &sn, sc);
            let mut buf = vec![0u8; (w * hh * 4) as usize];
            render_hud_scaled(&mut buf, sc, &sn, &c);
            assert_eq!(fnv(&buf, w, hh), h);
        }
    }
}

#[cfg(test)]
mod zoom {
    use super::golden::{cfg, snap};
    use super::*;
    use crate::config::{snap_zoom, ZOOM_STEPS};

    fn render(c: &HudConfig, sn: &HudSnapshot, sc: HudScale) -> (Vec<u8>, u32, u32, u32) {
        let (w, h) = measure_hud_scaled(c, sn, sc);
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let clipped = render_at(&mut buf, sc.sc(), sn, c);
        (buf, w, h, clipped)
    }

    #[test]
    fn ladder_is_exact_for_every_integer_base_and_zoom_step() {
        let totals: Vec<u32> = HudScale::ladder().iter().map(|s| s.total_milli()).collect();
        assert_eq!(totals, [1000, 1250, 1500, 1750, 2000, 2500, 3000, 3500, 4000, 5000, 6000]);
        for s in HudScale::ladder() {
            assert!(s.rep() == 1 || (s.rep() == 2 && [2000, 2500, 3000].contains(&s.atlas_milli())));
        }
        for (mode, base) in [(ScaleMode::X1, 1000u32), (ScaleMode::X2, 2000)] {
            for z in ZOOM_STEPS {
                let c = HudConfig { scale_mode: mode, zoom_pct: z, ..HudConfig::default() };
                let sc = HudScale::resolve(&c, 1920, 1080);
                assert_eq!(sc.total_milli(), base * z / 100, "base {base} zoom {z} must be exact");
            }
        }
        // Fractional desktop bases: largest crisp ladder entry not above base x zoom.
        let table: [(u32, u32, u32); 8] = [
            // (desktop %, zoom %, on-screen permille)
            (125, 100, 1250),
            (125, 150, 1750), // 1875 -> 1750
            (150, 150, 2000), // 2250 -> 2000
            (150, 200, 3000),
            (175, 100, 1750),
            (175, 175, 3000), // 3062 -> 3000
            (175, 300, 5000), // 5250 -> 5000
            (250, 300, 6000), // 7500 -> 6000 (top of the ladder)
        ];
        for (desk, z, want) in table {
            let c = HudConfig { desktop_scale: desk, zoom_pct: z, ..HudConfig::default() };
            assert_eq!(HudScale::resolve(&c, 1920, 1080).total_milli(), want, "desktop {desk}% zoom {z}%");
        }
        assert_eq!(snap_zoom(120), 125);
    }

    #[test]
    fn auto_base_rules() {
        let d = |desk: u32| HudConfig { desktop_scale: desk, ..HudConfig::default() };
        assert_eq!(HudScale::base_milli(&d(100), 1920, 1080), 1000);
        assert_eq!(HudScale::base_milli(&d(100), 3840, 2160), 2000);
        assert_eq!(HudScale::base_milli(&d(150), 1920, 1080), 1500);
        assert_eq!(HudScale::base_milli(&d(165), 1920, 1080), 1500, "snaps down");
        assert_eq!(HudScale::base_milli(&d(200), 1920, 1080), 2000);
        assert_eq!(HudScale::base_milli(&d(300), 3840, 2160), 3000);
        assert_eq!(HudScale::base_milli(&d(200), 960, 540), 1000, "tiny window ignores desktop scale");
        assert_eq!(HudScale::base_milli(&d(200), 0, 0), 2000, "unknown size trusts desktop scale");
    }

    #[test]
    fn tiny_window_on_200_desktop_stays_1x() {
        let c = HudConfig { desktop_scale: 200, ..HudConfig::default() };
        for p in HudPreset::ALL {
            let mut c = c.clone();
            c.apply_preset(p);
            let plan = plan_hud(&c, &snap(0), 960, 540);
            assert_eq!(plan.scale, HudScale::X1, "{p:?}");
        }
    }

    #[test]
    fn every_level_renders_unclipped_and_measure_matches_render() {
        for (p, smooth) in HudPreset::ALL.into_iter().flat_map(|p| [(p, false), (p, true)]) {
            for variant in 0..3 {
                let mut c = cfg(p, variant);
                c.text_smooth = smooth;
                let sn = snap(variant % 2);
                for sc in HudScale::ladder().into_iter().filter(|s| s.rep() == 1) {
                    let (buf, w, h, clipped) = render(&c, &sn, sc);
                    assert_eq!(clipped, 0, "{p:?} v{variant} smooth={smooth} @{}: {clipped} glyph px clipped", sc.atlas_milli());
                    assert!(buf.as_chunks::<4>().0.iter().any(|px| px[3] > 0));
                    // Size grows monotonically with the level.
                    let (w1, h1) = measure_hud_scaled(&c, &sn, HudScale::X1);
                    assert!(w >= w1 && h >= h1);
                }
            }
        }
    }

    #[test]
    fn minimalist_is_pure_1bit_and_tight_at_every_level() {
        let c = cfg(HudPreset::Minimalist, 0);
        let sn = snap(0);
        for sc in HudScale::ladder().into_iter().filter(|s| s.rep() == 1) {
            let (buf, w, h, _) = render(&c, &sn, sc);
            let mut max_x = 0;
            let mut max_y = 0;
            for (i, px) in buf.as_chunks::<4>().0.iter().enumerate() {
                assert!(px[3] == 0 || px[3] == 255, "@{} non-1-bit alpha {}", sc.atlas_milli(), px[3]);
                if px[3] == 255 {
                    max_x = max_x.max(i as u32 % w);
                    max_y = max_y.max(i as u32 / w);
                }
            }
            // Content reaches the measured right / bottom edge within the logical padding.
            let pad = Sc::new(sc.atlas_milli()).px(12) as u32;
            assert!(max_x + pad >= w - 1, "@{}: right gap {} > {pad}", sc.atlas_milli(), w - 1 - max_x);
            assert!(max_y + pad >= h - 1, "@{}: bottom gap {} > {pad}", sc.atlas_milli(), h - 1 - max_y);
        }
    }

    #[test]
    fn smooth_text_is_anti_aliased_and_measures_like_sharp() {
        for p in HudPreset::ALL {
            let mut c = cfg(p, 0);
            let sn = snap(0);
            for sc in HudScale::ladder().into_iter().filter(|s| s.rep() == 1) {
                c.text_smooth = false;
                let sharp = measure_hud_scaled(&c, &sn, sc);
                c.text_smooth = true;
                assert_eq!(measure_hud_scaled(&c, &sn, sc), sharp, "{p:?} @{}: layout depends on the text mode", sc.atlas_milli());
            }
        }
        // Smooth glyphs have partial coverage over a transparent HUD; outline pixels stay black.
        let mut c = cfg(HudPreset::Minimalist, 0);
        c.text_smooth = true;
        let (buf, ..) = render(&c, &snap(0), HudScale::X2);
        let px = buf.as_chunks::<4>().0;
        assert!(px.iter().any(|p| p[3] > 0 && p[3] < 255), "no anti-aliased edge");
        assert!(px.contains(&[0, 0, 0, 255]), "no solid outline core");
        // Every 8-bit atlas has the same pen metrics as its 1-bit twin.
        for tier in [FontTier::Sm, FontTier::Md, FontTier::Lg] {
            for l in ATLAS_LEVELS {
                let (lh, g1, _) = atlas_at(tier, l);
                let (lh8, g8, a8) = atlas_a8_at(tier, l);
                assert_eq!(lh, lh8);
                for (a, b) in g1.iter().zip(g8) {
                    assert_eq!((a.code, a.advance), (b.code, b.advance));
                    assert!(b.offset as usize + b.w as usize * b.h as usize <= a8.len());
                }
            }
        }
    }

    #[test]
    fn graph_auto_scale_is_zero_anchored_with_clean_ceilings() {
        let s = Sc::new(2000);
        let mut ms = [2.8f32; GRAPH_SAMPLES];
        for (peak, ceil, lbl) in [(2.9, 16.7, "16ms"), (16.7, 16.7, "16ms"), (21.0, 33.3, "33ms"), (45.0, 50.0, "50ms"), (99.0, 100.0, "100ms")] {
            ms[50] = peak;
            let g = GraphGeom::new(400, 60, s, GraphScale::Auto, &ms);
            assert_eq!((g.ceil_ms, g.label()), (ceil, lbl), "peak {peak}");
            // 0 ms is the bottom of the plot, the ceiling its top.
            assert_eq!(g.abs_y(0.0), (60 - 2 * s) as f32);
            assert_eq!(g.abs_y(ceil), (2 * s) as f32);
        }
        ms[50] = 40.0;
        assert_eq!(GraphGeom::new(400, 60, s, GraphScale::Ms16, &ms).ceil_ms, 16.7);
        assert_eq!(GraphGeom::new(400, 60, s, GraphScale::Ms33, &ms).ceil_ms, 33.3);
    }

    #[test]
    fn steady_frames_draw_a_flat_line_and_hitches_spike() {
        let sn = super::zoom::steady_with_hitches();
        let s = Sc::new(2000);
        let g = GraphGeom::new(424, 60, s, GraphScale::Auto, &sn.graph_ms);
        // 2.78–2.90 ms jitter: one row, near the bottom.
        let steady: Vec<f32> = sn.graph_ms.iter().copied().filter(|&v| v < 3.0).map(|v| g.y(v)).collect();
        assert!(steady.windows(2).all(|w| w[0] == w[1]), "steady frames wobble: {steady:?}");
        assert!(steady[0] > 60.0 * 0.6, "flat line should sit in the lower part of the plot");
        // A 9.4 ms hitch rises by its true height; 14.8 ms higher still.
        let (y9, y14) = (g.y(9.4), g.y(14.8));
        assert!(steady[0] - y9 > 10.0 && y9 > y14);
        assert_eq!((g.severity(2.9), g.severity(9.4), g.severity(14.8)), (0, 2, 2));
        // Relative severity: a locked 60 FPS game is steady, not red.
        let g60 = GraphGeom::new(424, 60, s, GraphScale::Auto, &[16.7; GRAPH_SAMPLES]);
        assert_eq!(g60.severity(16.9), 0);

        // Rendered: across the graph, the steady line occupies the same rows in every column
        // that has no hitch.
        for smooth in [false, true] {
            let mut c = HudConfig::default();
            c.apply_preset(HudPreset::Minimalist);
            c.theme = HudTheme::ObsidianCyan;
            c.show_graph = true;
            c.text_smooth = smooth;
            let (buf, w, h, _) = render(&c, &sn, HudScale::X2);
            let line = c.theme.palette(0).graph_ok;
            let rows_of = |x: u32| -> Vec<u32> {
                // Only the graph strip (the bottom 30 logical px plus padding).
                (h - 36 * 2..h).filter(|&y| { let i = ((y * w + x) * 4) as usize; buf[i..i + 3] == line[..3] && buf[i + 3] == 255 }).collect()
            };
            let probe: Vec<Vec<u32>> = (30..150).step_by(7).map(rows_of).collect();
            assert!(!probe[0].is_empty(), "smooth={smooth}: no line pixels");
            assert!(probe.windows(2).all(|p| p[0] == p[1]), "smooth={smooth}: line not flat {probe:?}");
            assert_eq!(probe[0].len() as i32, s.one(), "smooth={smooth}: line thickness");
        }
    }

    #[test]
    fn graph_columns_keep_the_worst_frame() {
        let mut ms = [3.0f32; GRAPH_SAMPLES];
        ms[57] = 14.0;
        for n in [1usize, 7, 30, 60, 119, 120] {
            let cols = graph_columns(&ms, n);
            assert_eq!(cols.len(), n);
            assert_eq!(cols.iter().copied().fold(0.0, f32::max), 14.0, "{n} columns lost the hitch");
        }
    }

    #[test]
    fn graph_window_covers_the_refresh_interval_without_losing_hitches() {
        // 1000 FPS for 1 s, one 15 ms hitch 300 ms ago: 120 frames would be only 120 ms.
        let mut dts = vec![1_000_000u64; 1000];
        dts[700] = 15_000_000;
        let g = graph_samples(&dts, 500_000_000);
        assert!(g.iter().all(|&v| v > 0.0));
        assert_eq!(g.iter().copied().fold(0.0, f32::max), 15.0);
        // Hitch older than the window: gone.
        assert_eq!(graph_samples(&dts, 100_000_000).iter().copied().fold(0.0, f32::max), 1.0);
        // Few frames: right-aligned, empty slots stay 0.
        let g = graph_samples(&[16_700_000; 10], 500_000_000);
        assert_eq!(&g[..GRAPH_SAMPLES - 10], &[0.0; GRAPH_SAMPLES - 10][..]);
        assert!((g[GRAPH_SAMPLES - 1] - 16.7).abs() < 1e-3);
        assert_eq!(graph_samples(&[], 1), [0.0; GRAPH_SAMPLES]);
    }

    #[test]
    fn minimalist_follows_every_theme_and_classic_keeps_its_colours() {
        let classic = [MIN_GPU_GREEN, MIN_CPU_CYAN, MIN_VRAM_PURPLE, MIN_RAM_PINK, MIN_AMBER];
        let sn = snap(0);
        for theme in HudTheme::ALL {
            let mut c = HudConfig::default();
            c.apply_preset(HudPreset::Minimalist);
            c.theme = theme;
            c.text_smooth = false;
            let (buf, ..) = render(&c, &sn, HudScale::X2);
            let px = buf.as_chunks::<4>().0;
            let has = |col: [u8; 4]| px.contains(&col);
            let ink = minimalist_ink(theme, &theme.palette(0));
            for (name, col) in [("gpu", ink.gpu), ("cpu", ink.cpu), ("vram", ink.vram), ("ram", ink.ram), ("accent", ink.accent)] {
                assert!(has(col), "{theme:?}: {name} label colour {col:?} missing");
            }
            if theme == HudTheme::ClassicMulti {
                assert!(classic.iter().all(|&col| has(col)));
            } else {
                assert!(!classic.iter().any(|&col| has(col)), "{theme:?} still draws classic colours");
            }
        }
        // Spike colours always stand out from the line.
        for theme in HudTheme::ALL {
            let pal = theme.palette(0);
            let (mid, spike) = graph_alert_colors(&pal);
            assert_ne!(mid[..3], pal.graph_ok[..3]);
            assert_ne!(spike[..3], pal.graph_ok[..3]);
        }
    }

    #[test]
    fn logo_cells_are_integer_squares() {
        for l in ATLAS_LEVELS {
            let s = Sc::new(l);
            let (sq, gap) = s.logo_cells();
            assert!(sq >= 3 && gap >= 1);
            assert_eq!(s.logo_w(), 3 * sq + 2 * gap);
        }
        assert_eq!(Sc::new(1000).logo_w(), 11);
        assert_eq!(Sc::new(2000).logo_w(), 22);
    }

    #[test]
    fn horizontal_compacts_before_shrinking() {
        // 2x base x 300% on a 1280-wide window.
        let mut c = HudConfig { scale_mode: ScaleMode::X2, zoom_pct: 300, ..HudConfig::default() };
        c.apply_preset(HudPreset::Horizontal);
        c.fps_limit = 141;
        let sn = snap(0);
        let plan = plan_hud(&c, &sn, 1280, 720);
        let used = plan.w * plan.scale.rep() + plan.scale.offset_px(c.offset_x) as u32;
        assert!(used <= 1280, "Horizontal must fit: {used} px");
        assert!(plan.cfg.show_fps && plan.cfg.show_frametime, "FPS + frametime never dropped");
        // The requested scale is kept: optional groups go first.
        assert_eq!(plan.scale.total_milli(), 6000);
        assert!(!plan.cfg.show_scheduler && !plan.cfg.show_ram && !plan.cfg.show_graph);
        assert!(plan.cfg != c);
        // A wide enough swapchain renders the full bar untouched (2x base x 200% on 4K; the
        // full bar at 6000 is wider than 3840 itself and is compacted even there).
        let c200 = HudConfig { zoom_pct: 200, ..c.clone() };
        let wide = plan_hud(&c200, &sn, 3840, 2160);
        assert_eq!((wide.scale.total_milli(), &wide.cfg), (4000, &c200));
        // Groups are dropped before the scale: at 1920 the requested 6000 still fits compacted.
        let mid = plan_hud(&c, &sn, 1920, 1080);
        assert_eq!(mid.scale.total_milli(), 6000);
        assert!(mid.w * 2 + mid.scale.offset_px(c.offset_x) as u32 <= 1920);
        // Other presets step the scale down instead.
        let mut card = c.clone();
        card.apply_preset(HudPreset::Full);
        let p = plan_hud(&card, &sn, 1280, 720);
        assert!(p.scale.total_milli() < 6000 && p.cfg == card);
        assert!(p.h * p.scale.rep() + p.scale.offset_px(c.offset_y) as u32 <= 720);
    }

    #[test]
    fn every_preset_and_zoom_fits_4k() {
        for p in HudPreset::ALL {
            for z in ZOOM_STEPS {
                for variant in 0..3 {
                    let mut c = cfg(p, variant);
                    c.zoom_pct = z;
                    c.scale_mode = ScaleMode::X2;
                    let sn = snap(variant % 2);
                    let plan = plan_hud(&c, &sn, 3840, 2160);
                    let pw = plan.w * plan.scale.rep() + plan.scale.offset_px(c.offset_x) as u32;
                    let ph = plan.h * plan.scale.rep() + plan.scale.offset_px(c.offset_y) as u32;
                    assert!(pw <= 3840 && ph <= 2160, "{p:?} z{z} v{variant}: {pw}x{ph}");
                }
            }
        }
    }

    #[test]
    fn cpu_power_unavailable_renders_na() {
        for p in [HudPreset::Full, HudPreset::Minimalist] {
            let mut c = cfg(p, 0);
            c.show_cpu_power = true;
            c.show_cpu_clock = false;
            let mut zero = snap(0);
            zero.cpu_watts = 0.0;
            let mut na = zero.clone();
            na.cpu_watts = f32::NAN;
            for sc in [HudScale::X1, HudScale::X2, HudScale::for_total(1500)] {
                let (bz, wz, hz, _) = render(&c, &zero, sc);
                let (bn, wn, hn, clipped) = render(&c, &na, sc);
                assert_eq!(clipped, 0);
                assert_eq!(wz, wn);
                let lit = |b: &[u8]| b.as_chunks::<4>().0.iter().filter(|px| px[3] == 255).count();
                if p == HudPreset::Minimalist {
                    // The CPU power row only exists for a real or an "n/a" value.
                    assert!(hn > hz, "{p:?}: n/a adds the CPU W row");
                } else {
                    assert_eq!(hz, hn);
                    assert_ne!(bz, bn, "{p:?}: n/a is drawn");
                    assert!(lit(&bn) >= lit(&bz));
                }
            }
        }
        // A real reading is unchanged.
        let c = cfg(HudPreset::Full, 0);
        let mut w = snap(0);
        w.cpu_watts = 95.0;
        let mut na = w.clone();
        na.cpu_watts = f32::NAN;
        assert_ne!(render(&c, &w, HudScale::X1).0, render(&c, &na, HudScale::X1).0);
    }

    /// `cargo test --release -p nfua-hud-rs --lib zoom::render_timing -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn render_timing() {
        for (p, smooth) in HudPreset::ALL.into_iter().flat_map(|p| [(p, false), (p, true)]) {
            let mut c = cfg(p, 1);
            c.text_smooth = smooth;
            c.show_graph = true;
            let sn = snap(1);
            for sc in [HudScale::X1, HudScale::X2, HudScale::for_total(3500)] {
                let (w, h) = measure_hud_scaled(&c, &sn, sc);
                let mut buf = vec![0u8; (w * h * 4) as usize];
                let n = 50;
                let t0 = std::time::Instant::now();
                for _ in 0..n {
                    render_at(&mut buf, sc.sc(), &sn, &c);
                }
                let us = t0.elapsed().as_micros() as f64 / n as f64;
                println!("TIMING {p:?} smooth={smooth} @{} {w}x{h}: {us:.0} us/frame", sc.atlas_milli());
            }
        }
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut c = 0xffff_ffffu32;
        for &b in data {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
            }
        }
        !c
    }

    /// Lossless RGB PNG (stored deflate blocks), composited over a dark game-like backdrop.
    fn write_png(path: &std::path::Path, rgba: &[u8], w: u32, h: u32) {
        let mut raw = Vec::with_capacity(((w * 3 + 1) * h) as usize);
        for y in 0..h {
            raw.push(0);
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let a = rgba[i + 3] as u32;
                let bg = if (x / 8 + y / 8) % 2 == 0 { [38u32, 44, 52] } else { [70, 78, 90] };
                for k in 0..3 {
                    raw.push(((rgba[i + k] as u32 * a + bg[k] * (255 - a)) / 255) as u8);
                }
            }
        }
        let mut z = vec![0x78, 0x01];
        for (i, chunk) in raw.chunks(65_535).enumerate() {
            let last = (i + 1) * 65_535 >= raw.len();
            z.push(u8::from(last));
            z.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
            z.extend_from_slice(&(!(chunk.len() as u16)).to_le_bytes());
            z.extend_from_slice(chunk);
        }
        let (mut a, mut b) = (1u32, 0u32);
        for &x in &raw {
            a = (a + x as u32) % 65_521;
            b = (b + a) % 65_521;
        }
        z.extend_from_slice(&((b << 16) | a).to_be_bytes());
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut chunk = |ty: &[u8], data: &[u8]| {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            let mut c = ty.to_vec();
            c.extend_from_slice(data);
            out.extend_from_slice(&c);
            out.extend_from_slice(&crc32(&c).to_be_bytes());
        };
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&w.to_be_bytes());
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        chunk(b"IHDR", &ihdr);
        chunk(b"IDAT", &z);
        chunk(b"IEND", &[]);
        std::fs::write(path, out).unwrap();
    }

    /// `cargo test -p nfua-hud-rs --lib zoom::dump_pngs -- --ignored` -> /tmp/nfua-zoom-check/
    /// A steady ~2.8 ms game with two real hitches (the graph tests' reference data).
    pub fn steady_with_hitches() -> HudSnapshot {
        let mut sn = snap(0);
        for (i, g) in sn.graph_ms.iter_mut().enumerate() {
            *g = 2.78 + ((i * 7) % 5) as f32 * 0.03;
        }
        sn.graph_ms[60] = 9.4;
        sn.graph_ms[95] = 14.8;
        sn.min_ft_ms = 2.78;
        sn.max_ft_ms = 14.8;
        sn
    }

    /// `cargo test -p nfua-hud-rs dump_polish -- --ignored`: every theme of the Minimalist
    /// preset (graph on) in Smooth and Sharp text, plus Esports, at 1x and 2x into /tmp.
    #[test]
    #[ignore]
    fn dump_polish() {
        let dir = std::path::Path::new("/tmp/nfua-hud-polish");
        std::fs::create_dir_all(dir).unwrap();
        let sn = steady_with_hitches();
        for (preset, tag) in [(HudPreset::Minimalist, "minimalist"), (HudPreset::Esports, "esports")] {
            for theme in HudTheme::ALL {
                for smooth in [true, false] {
                    let mut c = HudConfig::default();
                    c.apply_preset(preset);
                    c.theme = theme;
                    c.show_graph = true;
                    c.text_smooth = smooth;
                    for milli in [1000u32, 2000] {
                        let sc = HudScale { atlas_milli: milli, rep: 1 };
                        let (buf, w, h, clipped) = render(&c, &sn, sc);
                        assert_eq!(clipped, 0);
                        let name = format!("{tag}_{}_{}_{milli}.png", theme.as_str(), if smooth { "smooth" } else { "sharp" });
                        write_png(&dir.join(name), &buf, w, h);
                    }
                }
            }
        }
    }

    #[test]
    #[ignore]
    fn dump_pngs() {
        let dir = std::path::Path::new("/tmp/nfua-zoom-check");
        std::fs::create_dir_all(dir).unwrap();
        for p in HudPreset::ALL {
            for variant in [0u32, 1] {
                let c = cfg(p, variant);
                let sn = snap(variant);
                for sc in HudScale::ladder().into_iter().filter(|s| s.rep() == 1) {
                    let (buf, w, h, _) = render(&c, &sn, sc);
                    let name = format!("{}_v{variant}_{}.png", p.as_str(), sc.atlas_milli());
                    write_png(&dir.join(name), &buf, w, h);
                }
            }
        }
    }
}
