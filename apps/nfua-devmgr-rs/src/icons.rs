//! Modern flat-vector icon rasterizer on a 16x16 logical coordinate grid.
//!
//! Renders every device category icon, toolbar glyph, status overlay badge, and
//! tree chevron via 4x4 supersampled anti-aliasing into cached RGBA32 buffers so
//! iconography stays razor-sharp at 100%, 150%, and 200% HiDPI in both dark and
//! light themes.

use std::collections::HashMap;

use nfua_common_rs::shm_surface::ShmSurface;

use crate::theme::{Palette, Rgb};

const WHITE: Rgb = (0xff, 0xff, 0xff);
const INK_DARK: Rgb = (0x1a, 0x16, 0x08);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Badge {
    None,
    Warning,
    Disabled,
}

/// Straight-alpha RGBA32 icon buffer.
#[derive(Debug, Clone)]
pub struct IconBuf {
    pub w: u32,
    pub h: u32,
    /// Straight RGBA8 pixels.
    pub rgba: Vec<u8>,
}

impl IconBuf {
    fn new(w: u32, h: u32) -> Self {
        Self {
            w,
            h,
            rgba: vec![0u8; (w * h * 4) as usize],
        }
    }

    pub fn blit_to(&self, surf: &mut ShmSurface, dx: i32, dy: i32) {
        self.blit_to_clipped(surf, dx, dy, surf.height() as i32);
    }

    pub fn blit_to_clipped(&self, surf: &mut ShmSurface, dx: i32, dy: i32, max_y: i32) {
        let bw = surf.width() as i32;
        let bh = (surf.height() as i32).min(max_y);
        let stride = surf.width() as usize;
        let dst = surf.pixels_mut();
        for sy in 0..self.h as i32 {
            let py = dy + sy;
            if py < 0 || py >= bh {
                continue;
            }
            for sx in 0..self.w as i32 {
                let px = dx + sx;
                if px < 0 || px >= bw {
                    continue;
                }
                let soff = ((sy as u32 * self.w + sx as u32) * 4) as usize;
                let a = self.rgba[soff + 3] as u32;
                if a == 0 {
                    continue;
                }
                let sr = self.rgba[soff] as u32;
                let sg = self.rgba[soff + 1] as u32;
                let sb = self.rgba[soff + 2] as u32;
                let doff = (py as usize * stride + px as usize) * 4;
                if a == 255 {
                    dst[doff] = sb as u8;
                    dst[doff + 1] = sg as u8;
                    dst[doff + 2] = sr as u8;
                    dst[doff + 3] = 255;
                } else {
                    let inv = 255 - a;
                    dst[doff] = ((sb * a + dst[doff] as u32 * inv + 127) / 255) as u8;
                    dst[doff + 1] = ((sg * a + dst[doff + 1] as u32 * inv + 127) / 255) as u8;
                    dst[doff + 2] = ((sr * a + dst[doff + 2] as u32 * inv + 127) / 255) as u8;
                    dst[doff + 3] = 255;
                }
            }
        }
    }
}

/// Harmonious theme-adaptive color tokens for crisp iconography on dark and light surfaces.
struct IconTones {
    metal_top: Rgb,
    metal_bot: Rgb,
    metal_rim: Rgb,
    slate_top: Rgb,
    slate_bot: Rgb,
    slate_rim: Rgb,
    accent_top: Rgb,
    accent_bot: Rgb,
    accent_line: Rgb,
    indigo_top: Rgb,
    indigo_bot: Rgb,
    pcb_top: Rgb,
    pcb_bot: Rgb,
    pcb_rim: Rgb,
    teal_top: Rgb,
    teal_bot: Rgb,
    teal_rim: Rgb,
    gold_top: Rgb,
    gold_bot: Rgb,
    led_green: Rgb,
    amber_top: Rgb,
    amber_bot: Rgb,
    amber_rim: Rgb,
    coral_red: Rgb,
    badge_halo: Rgb,
    card_bg_top: Rgb,
    card_bg_bot: Rgb,
}

impl IconTones {
    fn from_pal(pal: &Palette) -> Self {
        if pal.light {
            Self {
                metal_top: (0xe2, 0xe8, 0xf0),
                metal_bot: (0xb6, 0xc2, 0xd0),
                metal_rim: (0x4b, 0x58, 0x68),
                slate_top: (0x44, 0x50, 0x60),
                slate_bot: (0x2a, 0x33, 0x3f),
                slate_rim: (0x1c, 0x22, 0x2b),
                accent_top: (0x48, 0xb8, 0xf8),
                accent_bot: (0x14, 0x6c, 0xc4),
                accent_line: (0x0e, 0x6e, 0xc8),
                indigo_top: (0x3b, 0x82, 0xf6),
                indigo_bot: (0x1d, 0x4e, 0xb8),
                pcb_top: (0x2d, 0xa4, 0x68),
                pcb_bot: (0x1a, 0x74, 0x48),
                pcb_rim: (0x12, 0x52, 0x32),
                teal_top: (0x20, 0x9b, 0x96),
                teal_bot: (0x14, 0x6b, 0x68),
                teal_rim: (0x0e, 0x4d, 0x4b),
                gold_top: (0xf6, 0xca, 0x4a),
                gold_bot: (0xcf, 0x94, 0x1e),
                led_green: (0x22, 0xc5, 0x5e),
                amber_top: (0xff, 0xd6, 0x38),
                amber_bot: (0xee, 0x9b, 0x00),
                amber_rim: (0x6e, 0x43, 0x00),
                coral_red: (0xdc, 0x35, 0x45),
                badge_halo: (0xff, 0xff, 0xff),
                card_bg_top: (0xff, 0xff, 0xff),
                card_bg_bot: (0xe6, 0xec, 0xf2),
            }
        } else {
            Self {
                metal_top: (0xe4, 0xeb, 0xf3),
                metal_bot: (0xa8, 0xb5, 0xc4),
                metal_rim: (0x62, 0x70, 0x80),
                slate_top: (0x54, 0x62, 0x74),
                slate_bot: (0x34, 0x3e, 0x4b),
                slate_rim: (0x7a, 0x88, 0x99),
                accent_top: (0x5c, 0xc8, 0xff),
                accent_bot: (0x1e, 0x7c, 0xd6),
                accent_line: (0x4c, 0xc2, 0xff),
                indigo_top: (0x4b, 0x90, 0xff),
                indigo_bot: (0x22, 0x5b, 0xcc),
                pcb_top: (0x34, 0xb5, 0x74),
                pcb_bot: (0x1e, 0x82, 0x52),
                pcb_rim: (0x4c, 0xc9, 0x8a),
                teal_top: (0x2a, 0xb0, 0xaa),
                teal_bot: (0x18, 0x78, 0x74),
                teal_rim: (0x48, 0xc8, 0xc2),
                gold_top: (0xfc, 0xd6, 0x5c),
                gold_bot: (0xd8, 0x9d, 0x26),
                led_green: (0x34, 0xd3, 0x69),
                amber_top: (0xff, 0xdb, 0x47),
                amber_bot: (0xf4, 0xa6, 0x08),
                amber_rim: (0x5a, 0x38, 0x00),
                coral_red: (0xef, 0x4b, 0x58),
                badge_halo: (0x15, 0x17, 0x1b),
                card_bg_top: (0x34, 0x3c, 0x47),
                card_bg_bot: (0x26, 0x2c, 0x35),
            }
        }
    }
}

fn lerp_rgb(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    (
        (a.0 as f32 * inv + b.0 as f32 * t).round().clamp(0.0, 255.0) as u8,
        (a.1 as f32 * inv + b.1 as f32 * t).round().clamp(0.0, 255.0) as u8,
        (a.2 as f32 * inv + b.2 as f32 * t).round().clamp(0.0, 255.0) as u8,
    )
}

fn shade(c: Rgb, factor: f32) -> Rgb {
    (
        (c.0 as f32 * factor).round().clamp(0.0, 255.0) as u8,
        (c.1 as f32 * factor).round().clamp(0.0, 255.0) as u8,
        (c.2 as f32 * factor).round().clamp(0.0, 255.0) as u8,
    )
}

/// 16x16 logical vector canvas rendered via 4x4 SSAA into an `IconBuf`.
struct Canvas16 {
    size: u32,
    ss: u32,
    w: usize,
    /// High-res RGBA buffer (size*ss x size*ss).
    hi: Vec<u8>,
}

impl Canvas16 {
    fn new(size: u32) -> Self {
        let ss = 4u32;
        let w = (size * ss) as usize;
        Self {
            size,
            ss,
            w,
            hi: vec![0u8; w * w * 4],
        }
    }

    fn scale(&self) -> f32 {
        (self.size * self.ss) as f32 / 16.0
    }

    fn blend_px(&mut self, x: i32, y: i32, col: Rgb, a: u8) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.w as i32 || a == 0 {
            return;
        }
        let off = (y as usize * self.w + x as usize) * 4;
        if a == 255 || self.hi[off + 3] == 0 {
            self.hi[off] = col.0;
            self.hi[off + 1] = col.1;
            self.hi[off + 2] = col.2;
            self.hi[off + 3] = a;
            return;
        }
        let sa = a as u32;
        let da = self.hi[off + 3] as u32;
        let out_a = sa + (da * (255 - sa) + 127) / 255;
        if out_a == 0 {
            return;
        }
        let inv = 255 - sa;
        self.hi[off] = ((col.0 as u32 * sa + self.hi[off] as u32 * da * inv / 255) / out_a) as u8;
        self.hi[off + 1] =
            ((col.1 as u32 * sa + self.hi[off + 1] as u32 * da * inv / 255) / out_a) as u8;
        self.hi[off + 2] =
            ((col.2 as u32 * sa + self.hi[off + 2] as u32 * da * inv / 255) / out_a) as u8;
        self.hi[off + 3] = out_a.min(255) as u8;
    }

    #[allow(clippy::too_many_arguments)]
    fn rrect_grad(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        r: f32,
        fill: Option<(Rgb, Rgb)>,
        stroke: Option<(Rgb, f32)>,
    ) {
        let s = self.scale();
        let rad = r.clamp(0.0, (w * 0.5).min(h * 0.5));
        let pad = stroke.map(|(_, lw)| lw * 0.6).unwrap_or(0.0) + 0.5;
        let x0 = ((x - pad) * s).floor() as i32;
        let y0 = ((y - pad) * s).floor() as i32;
        let x1 = ((x + w + pad) * s).ceil() as i32;
        let y1 = ((y + h + pad) * s).ceil() as i32;
        let half_w = w * 0.5;
        let half_h = h * 0.5;
        let cx = x + half_w;
        let cy = y + half_h;
        let inv_h = 1.0 / h.max(1e-4);

        for py in y0..=y1 {
            let fy = (py as f32 + 0.5) / s;
            let t = ((fy - y) * inv_h).clamp(0.0, 1.0);
            let grad_col = fill.map(|(top, bot)| lerp_rgb(top, bot, t));
            for px in x0..=x1 {
                let fx = (px as f32 + 0.5) / s;
                let qx = (fx - cx).abs() - (half_w - rad);
                let qy = (fy - cy).abs() - (half_h - rad);
                let dist = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - rad;
                if let Some(col) = grad_col {
                    if dist <= 0.0 {
                        self.blend_px(px, py, col, 255);
                    }
                }
                if let Some((col, lw)) = stroke {
                    if dist.abs() <= lw * 0.5 {
                        self.blend_px(px, py, col, 255);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn rrect(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        r: f32,
        fill: Option<Rgb>,
        stroke: Option<(Rgb, f32)>,
    ) {
        self.rrect_grad(x, y, w, h, r, fill.map(|c| (c, c)), stroke);
    }

    #[allow(clippy::too_many_arguments)]
    fn rrect_alpha(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, col: Rgb, a: u8) {
        let s = self.scale();
        let rad = r.clamp(0.0, (w * 0.5).min(h * 0.5));
        let x0 = ((x - 0.5) * s).floor() as i32;
        let y0 = ((y - 0.5) * s).floor() as i32;
        let x1 = ((x + w + 0.5) * s).ceil() as i32;
        let y1 = ((y + h + 0.5) * s).ceil() as i32;
        let half_w = w * 0.5;
        let half_h = h * 0.5;
        let cx = x + half_w;
        let cy = y + half_h;
        for py in y0..=y1 {
            let fy = (py as f32 + 0.5) / s;
            for px in x0..=x1 {
                let fx = (px as f32 + 0.5) / s;
                let qx = (fx - cx).abs() - (half_w - rad);
                let qy = (fy - cy).abs() - (half_h - rad);
                let dist = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - rad;
                if dist <= 0.0 {
                    self.blend_px(px, py, col, a);
                }
            }
        }
    }

    fn circle_grad(
        &mut self,
        cx: f32,
        cy: f32,
        r: f32,
        fill: Option<(Rgb, Rgb)>,
        stroke: Option<(Rgb, f32)>,
    ) {
        let s = self.scale();
        let pad = stroke.map(|(_, lw)| lw * 0.6).unwrap_or(0.0) + 0.5;
        let x0 = ((cx - r - pad) * s).floor() as i32;
        let y0 = ((cy - r - pad) * s).floor() as i32;
        let x1 = ((cx + r + pad) * s).ceil() as i32;
        let y1 = ((cy + r + pad) * s).ceil() as i32;
        let inv_d = 1.0 / (2.0 * r).max(1e-4);
        for py in y0..=y1 {
            let fy = (py as f32 + 0.5) / s;
            let t = ((fy - (cy - r)) * inv_d).clamp(0.0, 1.0);
            let grad_col = fill.map(|(top, bot)| lerp_rgb(top, bot, t));
            for px in x0..=x1 {
                let fx = (px as f32 + 0.5) / s;
                let dist = (fx - cx).hypot(fy - cy) - r;
                if let Some(col) = grad_col {
                    if dist <= 0.0 {
                        self.blend_px(px, py, col, 255);
                    }
                }
                if let Some((col, lw)) = stroke {
                    if dist.abs() <= lw * 0.5 {
                        self.blend_px(px, py, col, 255);
                    }
                }
            }
        }
    }

    fn circle(
        &mut self,
        cx: f32,
        cy: f32,
        r: f32,
        fill: Option<Rgb>,
        stroke: Option<(Rgb, f32)>,
    ) {
        self.circle_grad(cx, cy, r, fill.map(|c| (c, c)), stroke);
    }

    fn circle_alpha(&mut self, cx: f32, cy: f32, r: f32, col: Rgb, a: u8) {
        let s = self.scale();
        let x0 = ((cx - r - 0.5) * s).floor() as i32;
        let y0 = ((cy - r - 0.5) * s).floor() as i32;
        let x1 = ((cx + r + 0.5) * s).ceil() as i32;
        let y1 = ((cy + r + 0.5) * s).ceil() as i32;
        for py in y0..=y1 {
            let fy = (py as f32 + 0.5) / s;
            for px in x0..=x1 {
                let fx = (px as f32 + 0.5) / s;
                if (fx - cx).hypot(fy - cy) <= r {
                    self.blend_px(px, py, col, a);
                }
            }
        }
    }

    fn ellipse(
        &mut self,
        cx: f32,
        cy: f32,
        rx: f32,
        ry: f32,
        fill: Option<Rgb>,
        stroke: Option<(Rgb, f32)>,
    ) {
        let s = self.scale();
        let rx = rx.max(0.001);
        let ry = ry.max(0.001);
        let pad = stroke.map(|(_, lw)| lw * 0.6).unwrap_or(0.0) + 0.5;
        let x0 = ((cx - rx - pad) * s).floor() as i32;
        let y0 = ((cy - ry - pad) * s).floor() as i32;
        let x1 = ((cx + rx + pad) * s).ceil() as i32;
        let y1 = ((cy + ry + pad) * s).ceil() as i32;
        let avg_r = (rx + ry) * 0.5;
        for py in y0..=y1 {
            let fy = (py as f32 + 0.5) / s;
            for px in x0..=x1 {
                let fx = (px as f32 + 0.5) / s;
                let nx = (fx - cx) / rx;
                let ny = (fy - cy) / ry;
                let d = (nx * nx + ny * ny).sqrt();
                if let Some(col) = fill {
                    if d <= 1.0 {
                        self.blend_px(px, py, col, 255);
                    }
                }
                if let Some((col, lw)) = stroke {
                    if ((d - 1.0) * avg_r).abs() <= lw * 0.5 {
                        self.blend_px(px, py, col, 255);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn arc(
        &mut self,
        cx: f32,
        cy: f32,
        rx: f32,
        ry: f32,
        start_deg: f32,
        span_deg: f32,
        col: Rgb,
        lw: f32,
    ) {
        let steps = ((span_deg.abs() / 3.0).ceil() as usize).max(10);
        let mut prev = None;
        for i in 0..=steps {
            let deg = start_deg + span_deg * (i as f32 / steps as f32);
            let rad = deg.to_radians();
            // Angles run CCW from 3 o'clock in screen-space (y grows downward)
            let px = cx + rx * rad.cos();
            let py = cy - ry * rad.sin();
            if let Some((lx, ly)) = prev {
                self.line(lx, ly, px, py, col, lw);
            }
            prev = Some((px, py));
        }
    }

    fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, col: Rgb, lw: f32) {
        self.line_alpha(x0, y0, x1, y1, col, 255, lw);
    }

    #[allow(clippy::too_many_arguments)]
    fn line_alpha(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, col: Rgb, a: u8, lw: f32) {
        let s = self.scale();
        let half = (lw * 0.5).max(0.2);
        let min_x = ((x0.min(x1) - half - 0.5) * s).floor() as i32;
        let max_x = ((x0.max(x1) + half + 0.5) * s).ceil() as i32;
        let min_y = ((y0.min(y1) - half - 0.5) * s).floor() as i32;
        let max_y = ((y0.max(y1) + half + 0.5) * s).ceil() as i32;
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len2 = dx * dx + dy * dy;
        for py in min_y..=max_y {
            let fy = (py as f32 + 0.5) / s;
            for px in min_x..=max_x {
                let fx = (px as f32 + 0.5) / s;
                let t = if len2 > 1e-6 {
                    (((fx - x0) * dx + (fy - y0) * dy) / len2).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let cx = x0 + t * dx;
                let cy = y0 + t * dy;
                if (fx - cx).hypot(fy - cy) <= half {
                    self.blend_px(px, py, col, a);
                }
            }
        }
    }

    fn polyline(&mut self, pts: &[(f32, f32)], col: Rgb, lw: f32) {
        for w in pts.windows(2) {
            self.line(w[0].0, w[0].1, w[1].0, w[1].1, col, lw);
        }
    }

    fn cubic(
        &mut self,
        p0: (f32, f32),
        p1: (f32, f32),
        p2: (f32, f32),
        p3: (f32, f32),
        col: Rgb,
        lw: f32,
    ) {
        let steps = 24usize;
        let mut prev = p0;
        for i in 1..=steps {
            let t = i as f32 / steps as f32;
            let u = 1.0 - t;
            let x = u * u * u * p0.0
                + 3.0 * u * u * t * p1.0
                + 3.0 * u * t * t * p2.0
                + t * t * t * p3.0;
            let y = u * u * u * p0.1
                + 3.0 * u * u * t * p1.1
                + 3.0 * u * t * t * p2.1
                + t * t * t * p3.1;
            self.line(prev.0, prev.1, x, y, col, lw);
            prev = (x, y);
        }
    }

    fn poly_grad(
        &mut self,
        pts: &[(f32, f32)],
        fill: Option<(Rgb, Rgb)>,
        stroke: Option<(Rgb, f32)>,
    ) {
        if pts.len() < 3 {
            return;
        }
        let s = self.scale();
        if let Some((top, bot)) = fill {
            let mut min_x = f32::INFINITY;
            let mut max_x = f32::NEG_INFINITY;
            let mut min_y = f32::INFINITY;
            let mut max_y = f32::NEG_INFINITY;
            for &(x, y) in pts {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
            let x0 = (min_x * s).floor() as i32;
            let x1 = (max_x * s).ceil() as i32;
            let y0 = (min_y * s).floor() as i32;
            let y1 = (max_y * s).ceil() as i32;
            let inv_h = 1.0 / (max_y - min_y).max(1e-4);
            for py in y0..=y1 {
                let fy = (py as f32 + 0.5) / s;
                let col = lerp_rgb(top, bot, (fy - min_y) * inv_h);
                for px in x0..=x1 {
                    let fx = (px as f32 + 0.5) / s;
                    if point_in_poly(fx, fy, pts) {
                        self.blend_px(px, py, col, 255);
                    }
                }
            }
        }
        if let Some((col, lw)) = stroke {
            for i in 0..pts.len() {
                let a = pts[i];
                let b = pts[(i + 1) % pts.len()];
                self.line(a.0, a.1, b.0, b.1, col, lw);
            }
        }
    }

    fn rounded_tri(
        &mut self,
        a: (f32, f32),
        b: (f32, f32),
        c_pt: (f32, f32),
        corner_r: f32,
        fill: Option<(Rgb, Rgb)>,
        stroke: Option<(Rgb, f32)>,
    ) {
        let s = self.scale();
        let pad = corner_r + stroke.map(|(_, lw)| lw * 0.6).unwrap_or(0.0) + 0.5;
        let min_x = a.0.min(b.0).min(c_pt.0) - pad;
        let max_x = a.0.max(b.0).max(c_pt.0) + pad;
        let min_y = a.1.min(b.1).min(c_pt.1) - pad;
        let max_y = a.1.max(b.1).max(c_pt.1) + pad;
        let x0 = (min_x * s).floor() as i32;
        let x1 = (max_x * s).ceil() as i32;
        let y0 = (min_y * s).floor() as i32;
        let y1 = (max_y * s).ceil() as i32;
        let top_y = a.1.min(b.1).min(c_pt.1) - corner_r;
        let bot_y = a.1.max(b.1).max(c_pt.1) + corner_r;
        let inv_h = 1.0 / (bot_y - top_y).max(1e-4);

        for py in y0..=y1 {
            let fy = (py as f32 + 0.5) / s;
            let grad_col = fill.map(|(top, bot)| lerp_rgb(top, bot, (fy - top_y) * inv_h));
            for px in x0..=x1 {
                let fx = (px as f32 + 0.5) / s;
                let dist = sd_triangle((fx, fy), a, b, c_pt) - corner_r;
                if let Some(col) = grad_col {
                    if dist <= 0.0 {
                        self.blend_px(px, py, col, 255);
                    }
                }
                if let Some((col, lw)) = stroke {
                    if dist.abs() <= lw * 0.5 {
                        self.blend_px(px, py, col, 255);
                    }
                }
            }
        }
    }

    fn finish(self, ghost: bool) -> IconBuf {
        let mut out = IconBuf::new(self.size, self.size);
        let ss = self.ss as usize;
        let area = (ss * ss) as u32;
        for y in 0..self.size as usize {
            for x in 0..self.size as usize {
                let mut ar = 0u32;
                let mut ag = 0u32;
                let mut ab = 0u32;
                let mut aa = 0u32;
                for sy in 0..ss {
                    let row = (y * ss + sy) * self.w;
                    for sx in 0..ss {
                        let off = (row + x * ss + sx) * 4;
                        let a = self.hi[off + 3] as u32;
                        ar += self.hi[off] as u32 * a;
                        ag += self.hi[off + 1] as u32 * a;
                        ab += self.hi[off + 2] as u32 * a;
                        aa += a;
                    }
                }
                let doff = (y * self.size as usize + x) * 4;
                if aa > 0 {
                    let mut alpha = (aa + area / 2) / area;
                    if ghost {
                        alpha = (alpha * 110 + 127) / 255;
                    }
                    out.rgba[doff] = (ar / aa).min(255) as u8;
                    out.rgba[doff + 1] = (ag / aa).min(255) as u8;
                    out.rgba[doff + 2] = (ab / aa).min(255) as u8;
                    out.rgba[doff + 3] = alpha.min(255) as u8;
                }
            }
        }
        out
    }
}

fn point_in_poly(x: f32, y: f32, pts: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let n = pts.len();
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = pts[i];
        let (xj, yj) = pts[j];
        if ((yi > y) != (yj > y)) && (x < (xj - xi) * (y - yi) / (yj - yi + 1e-12) + xi) {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn sd_triangle(p: (f32, f32), p0: (f32, f32), p1: (f32, f32), p2: (f32, f32)) -> f32 {
    let e0 = (p1.0 - p0.0, p1.1 - p0.1);
    let e1 = (p2.0 - p1.0, p2.1 - p1.1);
    let e2 = (p0.0 - p2.0, p0.1 - p2.1);
    let v0 = (p.0 - p0.0, p.1 - p0.1);
    let v1 = (p.0 - p1.0, p.1 - p1.1);
    let v2 = (p.0 - p2.0, p.1 - p2.1);

    let dot = |u: (f32, f32), v: (f32, f32)| u.0 * v.0 + u.1 * v.1;
    let cross = |u: (f32, f32), v: (f32, f32)| u.0 * v.1 - u.1 * v.0;

    let t0 = (dot(v0, e0) / dot(e0, e0).max(1e-12)).clamp(0.0, 1.0);
    let t1 = (dot(v1, e1) / dot(e1, e1).max(1e-12)).clamp(0.0, 1.0);
    let t2 = (dot(v2, e2) / dot(e2, e2).max(1e-12)).clamp(0.0, 1.0);

    let pq0 = (v0.0 - e0.0 * t0, v0.1 - e0.1 * t0);
    let pq1 = (v1.0 - e1.0 * t1, v1.1 - e1.1 * t1);
    let pq2 = (v2.0 - e2.0 * t2, v2.1 - e2.1 * t2);

    let s = cross(e0, e2).signum();
    let d0 = (dot(pq0, pq0), s * cross(v0, e0));
    let d1 = (dot(pq1, pq1), s * cross(v1, e1));
    let d2 = (dot(pq2, pq2), s * cross(v2, e2));

    let d_sq = d0.0.min(d1.0).min(d2.0);
    let inside = d0.1.min(d1.1).min(d2.1);
    -d_sq.sqrt() * inside.signum()
}

fn draw_display_panel(
    c: &mut Canvas16,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    stand: bool,
    t: &IconTones,
) {
    let cx = x + w * 0.5;
    if stand {
        c.rrect_grad(
            cx - 1.2,
            y + h - 0.3,
            2.4,
            2.1,
            0.35,
            Some((t.metal_top, t.metal_bot)),
            Some((t.metal_rim, 0.45)),
        );
        c.rrect_grad(
            cx - (w * 0.27),
            y + h + 1.5,
            w * 0.54,
            1.2,
            0.55,
            Some((t.metal_top, t.metal_bot)),
            Some((t.metal_rim, 0.5)),
        );
    }
    c.rrect_grad(
        x,
        y,
        w,
        h,
        1.25,
        Some((t.slate_top, t.slate_bot)),
        Some((t.slate_rim, 0.7)),
    );
    let pad = 1.05;
    let sw = (w - pad * 2.0).max(2.0);
    let sh = (h - pad * 2.0 - 0.35).max(2.0);
    c.rrect_grad(
        x + pad,
        y + pad,
        sw,
        sh,
        0.55,
        Some((t.accent_top, t.accent_bot)),
        None,
    );
    // Subtle diagonal glass highlight
    c.line_alpha(
        x + pad + sw * 0.16,
        y + pad + sh * 0.85,
        x + pad + sw * 0.56,
        y + pad + sh * 0.14,
        WHITE,
        52,
        1.35,
    );
    c.line_alpha(
        x + pad + sw * 0.42,
        y + pad + sh * 0.85,
        x + pad + sw * 0.74,
        y + pad + sh * 0.22,
        WHITE,
        28,
        0.75,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_pcie_board(
    c: &mut Canvas16,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    top: Rgb,
    bot: Rgb,
    rim: Rgb,
    t: &IconTones,
) {
    // Crisp gold PCIe edge fingers with keying gap
    for &(px, pw) in &[
        (x + 1.6, 1.3),
        (x + 3.4, 1.3),
        (x + 6.0, 1.3),
        (x + 7.8, 1.3),
        (x + 9.6, 1.3),
        (x + 11.4, 1.3),
    ] {
        if px + pw <= x + w - 0.8 {
            c.rrect_grad(px, y + h - 0.4, pw, 2.0, 0.3, Some((t.gold_top, t.gold_bot)), None);
        }
    }
    c.rrect_grad(x, y, w, h, 1.15, Some((top, bot)), Some((rim, 0.7)));
    c.rrect_alpha(x + 1.0, y + 0.55, w - 2.0, 0.8, 0.35, WHITE, 45);
}

fn draw_device_key(c: &mut Canvas16, key: &str, pal: &Palette) {
    let t = IconTones::from_pal(pal);
    match key {
        "computer" => {
            // Modern desktop workstation: widescreen display + compact vertical tower
            draw_display_panel(c, 0.6, 1.8, 11.2, 8.2, true, &t);
            // Compact vertical PC tower on the right
            c.rrect_grad(
                10.4,
                3.4,
                5.0,
                11.0,
                1.05,
                Some((t.slate_top, t.slate_bot)),
                Some((t.slate_rim, 0.7)),
            );
            c.rrect_alpha(11.1, 4.0, 3.6, 0.65, 0.3, WHITE, 48);
            c.rrect(11.4, 5.4, 3.0, 0.9, 0.35, Some(t.metal_bot), None);
            c.rrect(11.4, 7.1, 3.0, 0.8, 0.35, Some(t.metal_rim), None);
            c.circle(12.9, 12.1, 0.82, Some(t.led_green), None);
        }
        "monitor" => {
            draw_display_panel(c, 0.8, 1.8, 14.4, 9.5, true, &t);
            c.circle(8.0, 10.65, 0.36, Some(t.led_green), None);
        }
        "audioendpoint" => {
            // Sleek modern speaker cone + smooth concentric acoustic arcs
            c.poly_grad(
                &[
                    (1.5, 5.6),
                    (4.5, 5.6),
                    (8.4, 2.3),
                    (8.4, 13.7),
                    (4.5, 10.4),
                    (1.5, 10.4),
                ],
                Some((t.metal_top, t.metal_bot)),
                Some((t.metal_rim, 0.75)),
            );
            c.rrect(1.4, 5.4, 3.2, 5.2, 0.9, Some(t.slate_top), Some((t.slate_rim, 0.65)));
            c.arc(8.6, 8.0, 2.6, 3.0, -56.0, 112.0, t.accent_line, 1.25);
            c.arc(8.6, 8.0, 5.1, 5.5, -52.0, 104.0, t.accent_top, 1.2);
        }
        "battery" => {
            // Rounded horizontal battery with metallic terminal and glowing emerald charge bar
            c.rrect_grad(
                13.2,
                6.0,
                2.0,
                4.0,
                0.75,
                Some((t.metal_top, t.metal_bot)),
                Some((t.metal_rim, 0.6)),
            );
            c.rrect_grad(
                0.9,
                3.6,
                12.6,
                8.8,
                1.65,
                Some((t.slate_top, t.slate_bot)),
                Some((t.metal_top, 0.85)),
            );
            c.rrect_grad(
                2.3,
                5.0,
                7.6,
                6.0,
                0.9,
                Some((t.led_green, t.pcb_bot)),
                None,
            );
            c.rrect_alpha(2.7, 5.4, 6.8, 1.2, 0.45, WHITE, 68);
        }
        "bluetooth" => {
            // Crisp vertical royal-indigo pill + pure-white Bluetooth rune
            c.rrect_grad(
                2.6,
                0.8,
                10.8,
                14.4,
                5.2,
                Some((t.indigo_top, t.indigo_bot)),
                Some((shade(t.indigo_bot, 0.75), 0.65)),
            );
            c.rrect_alpha(4.8, 1.5, 6.4, 1.1, 0.55, WHITE, 55);
            c.polyline(
                &[
                    (5.2, 5.2),
                    (10.6, 10.4),
                    (8.0, 12.8),
                    (8.0, 3.2),
                    (10.6, 5.6),
                    (5.2, 10.8),
                ],
                WHITE,
                1.3,
            );
        }
        "camera" => {
            // Sleek compact camera / webcam body with layered optical lens
            c.rrect_grad(
                5.1,
                2.3,
                5.8,
                2.4,
                0.9,
                Some((t.slate_top, t.slate_bot)),
                Some((t.slate_rim, 0.65)),
            );
            c.rrect_grad(
                1.0,
                3.9,
                14.0,
                9.8,
                1.85,
                Some((t.slate_top, t.slate_bot)),
                Some((t.slate_rim, 0.75)),
            );
            c.rrect_alpha(2.4, 4.4, 11.2, 0.85, 0.4, WHITE, 42);
            // Multi-ring lens
            c.circle_grad(8.0, 8.8, 3.45, Some((t.metal_top, t.metal_bot)), Some((t.metal_rim, 0.6)));
            c.circle(8.0, 8.8, 2.35, Some(t.indigo_bot), None);
            c.circle_grad(8.0, 8.8, 1.55, Some((t.accent_top, t.accent_bot)), None);
            c.circle(7.35, 8.1, 0.52, Some(WHITE), None);
            // Status indicator dot
            c.circle(12.8, 5.8, 0.68, Some(t.coral_red), None);
        }
        "cdrom" => {
            // Sleek metallic optical disc with crisp sheen arcs and spindle hub
            c.circle_grad(
                8.0,
                8.0,
                6.7,
                Some((t.metal_top, t.metal_bot)),
                Some((t.metal_rim, 0.8)),
            );
            c.arc(8.0, 8.0, 4.5, 4.5, 22.0, 62.0, t.accent_top, 1.75);
            c.arc(8.0, 8.0, 4.5, 4.5, 202.0, 62.0, WHITE, 1.55);
            c.circle_grad(
                8.0,
                8.0,
                2.45,
                Some((t.slate_top, t.slate_bot)),
                Some((t.metal_rim, 0.55)),
            );
            c.circle(8.0, 8.0, 1.1, Some(t.badge_halo), Some((t.slate_rim, 0.5)));
        }
        "disk" => {
            // Modern anodized SSD / storage drive with recessed bay and emerald LED
            c.rrect_grad(
                1.3,
                2.3,
                13.4,
                11.4,
                1.75,
                Some((t.metal_top, t.metal_bot)),
                Some((t.metal_rim, 0.75)),
            );
            c.rrect_alpha(2.4, 2.9, 11.2, 1.0, 0.45, WHITE, 75);
            // Subtle engraved drive detail & precision screw dots
            c.rrect(3.6, 5.3, 6.8, 1.05, 0.5, Some(t.metal_rim), None);
            c.circle(2.8, 3.9, 0.45, Some(t.metal_rim), None);
            c.circle(13.2, 3.9, 0.45, Some(t.metal_rim), None);
            // Dark recessed front bezel
            c.rrect_grad(
                1.5,
                9.1,
                13.0,
                4.4,
                1.3,
                Some((t.slate_top, t.slate_bot)),
                Some((t.slate_rim, 0.6)),
            );
            // Front ventilation notches + glowing emerald activity LED
            for i in 0..3 {
                c.rrect(
                    3.0 + i as f32 * 1.75,
                    10.7,
                    1.0,
                    1.2,
                    0.35,
                    Some(t.metal_bot),
                    None,
                );
            }
            c.rrect(10.6, 10.65, 2.5, 1.3, 0.6, Some(t.led_green), None);
        }
        "display" => {
            // Modern dual-fan Graphics Card (GPU) with metal I/O bracket and gold PCIe fingers
            for &(px, pw) in &[
                (3.6, 1.25),
                (5.3, 1.25),
                (7.8, 1.25),
                (9.5, 1.25),
                (11.2, 1.25),
            ] {
                c.rrect_grad(px, 11.0, pw, 2.1, 0.3, Some((t.gold_top, t.gold_bot)), None);
            }
            // I/O bracket
            c.rrect_grad(
                0.7,
                2.2,
                1.35,
                11.4,
                0.45,
                Some((t.metal_top, t.metal_bot)),
                Some((t.metal_rim, 0.55)),
            );
            c.rrect(0.4, 2.2, 2.1, 0.95, 0.35, Some(t.metal_top), None);
            // Shroud body
            c.rrect_grad(
                2.0,
                3.4,
                13.3,
                8.0,
                1.25,
                Some((t.slate_top, t.slate_bot)),
                Some((t.slate_rim, 0.7)),
            );
            // Crisp azure top stripe
            c.rrect(3.1, 4.0, 11.0, 0.85, 0.4, Some(t.accent_line), None);
            // Dual cooling fans
            let fan_well = shade(t.slate_bot, 0.6);
            for &fcx in &[5.85f32, 11.45] {
                c.circle(fcx, 7.85, 2.35, Some(fan_well), Some((t.metal_rim, 0.55)));
                for deg in [20.0f32, 140.0, 260.0] {
                    let rad = deg.to_radians();
                    c.line(
                        fcx,
                        7.85,
                        fcx + 1.9 * rad.cos(),
                        7.85 - 1.9 * rad.sin(),
                        t.metal_bot,
                        0.6,
                    );
                }
                c.circle(fcx, 7.85, 0.82, Some(t.metal_top), None);
            }
        }
        "firmware" => {
            // Modern UEFI/firmware IC package with 4-sided gold leads and glowing azure silicon core
            for &pos in &[4.8f32, 8.0, 11.2] {
                c.rrect(pos - 0.55, 1.0, 1.1, 2.2, 0.3, Some(t.gold_top), None);
                c.rrect(pos - 0.55, 12.8, 1.1, 2.2, 0.3, Some(t.gold_bot), None);
                c.rrect(1.0, pos - 0.55, 2.2, 1.1, 0.3, Some(t.gold_top), None);
                c.rrect(12.8, pos - 0.55, 2.2, 1.1, 0.3, Some(t.gold_bot), None);
            }
            c.rrect_grad(
                2.7,
                2.7,
                10.6,
                10.6,
                1.5,
                Some((t.slate_top, t.slate_bot)),
                Some((t.slate_rim, 0.75)),
            );
            c.rrect_grad(
                5.1,
                5.1,
                5.8,
                5.8,
                0.95,
                Some((t.indigo_top, t.indigo_bot)),
                Some((t.accent_top, 0.55)),
            );
            c.rrect(6.8, 6.8, 2.4, 2.4, 0.45, Some(t.accent_top), None);
            c.circle(4.1, 4.1, 0.55, Some(t.gold_top), None);
        }
        "hid" => {
            // Sleek ergonomic gamepad / human interface controller
            c.line(8.0, 1.8, 8.0, 4.2, t.metal_rim, 1.05);
            c.rrect_grad(
                0.9,
                4.2,
                14.2,
                8.4,
                3.9,
                Some((t.metal_top, t.metal_bot)),
                Some((t.metal_rim, 0.75)),
            );
            c.rrect_alpha(3.2, 4.8, 9.6, 0.9, 0.45, WHITE, 75);
            // Crisp D-pad on left
            c.rrect(3.0, 7.75, 3.6, 1.3, 0.45, Some(t.slate_bot), None);
            c.rrect(4.15, 6.6, 1.3, 3.6, 0.45, Some(t.slate_bot), None);
            // Vibrant action buttons on right
            c.circle(10.5, 7.2, 1.05, Some(t.accent_line), None);
            c.circle(12.2, 9.1, 1.05, Some(t.led_green), None);
        }
        "hdc" => {
            // Modern IDE/ATA storage bus adapter card in crisp teal
            draw_pcie_board(c, 0.9, 3.6, 14.2, 8.2, t.teal_top, t.teal_bot, t.teal_rim, &t);
            // Wide horizontal pin-header shroud
            c.rrect(
                2.4,
                5.1,
                11.2,
                2.6,
                0.55,
                Some(t.slate_bot),
                Some((t.slate_rim, 0.5)),
            );
            for i in 0..5 {
                c.circle(3.8 + i as f32 * 2.1, 6.4, 0.42, Some(t.gold_top), None);
            }
            c.rrect(2.6, 8.8, 4.4, 1.7, 0.45, Some(t.metal_top), None);
            c.circle(12.4, 9.6, 0.62, Some(t.led_green), None);
        }
        "1394" => {
            // Modern IEEE 1394 high-speed port housing with recessed chamfered cavity
            c.rrect_grad(
                1.1,
                3.0,
                13.8,
                10.0,
                1.85,
                Some((t.metal_top, t.metal_bot)),
                Some((t.metal_rim, 0.8)),
            );
            c.poly_grad(
                &[
                    (3.2, 5.2),
                    (11.6, 5.2),
                    (13.2, 6.8),
                    (13.2, 9.2),
                    (11.6, 10.8),
                    (3.2, 10.8),
                ],
                Some((t.slate_top, t.slate_bot)),
                Some((t.slate_rim, 0.55)),
            );
            c.rrect(4.6, 7.3, 6.6, 1.4, 0.45, Some(t.gold_top), None);
        }
        "keyboard" => {
            // Sleek low-profile anodized aluminum keyboard with crisp keycaps
            c.rrect_grad(
                0.7,
                3.6,
                14.6,
                9.0,
                1.6,
                Some((t.metal_top, t.metal_bot)),
                Some((t.metal_rim, 0.75)),
            );
            c.rrect_alpha(2.0, 4.1, 12.0, 0.7, 0.35, WHITE, 75);
            for row in 0..2 {
                for col in 0..6 {
                    c.rrect(
                        1.9 + col as f32 * 2.1,
                        5.2 + row as f32 * 2.2,
                        1.5,
                        1.45,
                        0.38,
                        Some(t.slate_top),
                        None,
                    );
                }
            }
            // Bottom modifier keys + wide spacebar
            c.rrect(1.9, 9.7, 1.9, 1.4, 0.38, Some(t.slate_top), None);
            c.rrect(4.4, 9.7, 7.2, 1.4, 0.42, Some(t.slate_bot), None);
            c.rrect(12.2, 9.7, 1.9, 1.4, 0.38, Some(t.slate_top), None);
        }
        "mouse" => {
            // Sleek ergonomic wireless mouse with crisp azure scroll wheel pill
            c.rrect_grad(
                3.5,
                1.3,
                9.0,
                13.4,
                4.4,
                Some((t.metal_top, t.metal_bot)),
                Some((t.metal_rim, 0.8)),
            );
            c.rrect_alpha(5.3, 2.0, 5.4, 1.0, 0.5, WHITE, 80);
            c.line(8.0, 1.6, 8.0, 7.0, t.metal_rim, 0.7);
            c.line(3.8, 7.0, 12.2, 7.0, t.metal_rim, 0.7);
            c.rrect_grad(
                7.15,
                3.1,
                1.7,
                3.1,
                0.8,
                Some((t.accent_top, t.accent_bot)),
                Some((t.slate_rim, 0.45)),
            );
        }
        "net" => {
            // Modern connected network globe anchored to an Ethernet bus bar
            c.line(8.0, 10.6, 8.0, 13.5, t.metal_rim, 1.3);
            c.line(1.2, 13.5, 14.8, 13.5, t.metal_top, 1.35);
            c.rrect_grad(
                5.7,
                12.2,
                4.6,
                2.6,
                1.0,
                Some((t.accent_top, t.accent_bot)),
                Some((t.indigo_bot, 0.55)),
            );
            c.circle_grad(
                8.0,
                6.2,
                5.05,
                Some((t.accent_top, t.accent_bot)),
                Some((t.indigo_bot, 0.75)),
            );
            // Crisp globe grid lines
            c.line(3.3, 6.2, 12.7, 6.2, WHITE, 0.75);
            c.line(4.1, 3.9, 11.9, 3.9, (0xd4, 0xf0, 0xff), 0.65);
            c.line(4.1, 8.5, 11.9, 8.5, (0xd4, 0xf0, 0xff), 0.65);
            c.ellipse(8.0, 6.2, 2.35, 4.75, None, Some((WHITE, 0.75)));
        }
        "other" => {
            // Crisp rounded unknown-hardware card with bold modern question mark
            c.rrect_grad(
                1.8,
                1.4,
                12.4,
                13.2,
                2.1,
                Some((t.metal_top, t.metal_bot)),
                Some((t.metal_rim, 0.8)),
            );
            c.rrect_alpha(3.2, 2.1, 9.6, 0.9, 0.45, WHITE, 80);
            c.cubic((5.6, 6.1), (5.6, 3.4), (10.4, 3.4), (10.4, 5.9), t.slate_bot, 1.65);
            c.cubic((10.4, 5.9), (10.4, 7.8), (8.0, 7.8), (8.0, 9.6), t.slate_bot, 1.65);
            c.circle(8.0, 12.0, 0.95, Some(t.accent_line), None);
        }
        "ports" => {
            // Crisp DB-9 serial/parallel port flange with standoff screws and gold pins
            c.rrect_grad(
                0.7,
                3.4,
                14.6,
                9.2,
                2.0,
                Some((t.metal_top, t.metal_bot)),
                Some((t.metal_rim, 0.75)),
            );
            c.circle(2.2, 8.0, 0.8, Some(t.metal_rim), None);
            c.circle(13.8, 8.0, 0.8, Some(t.metal_rim), None);
            c.poly_grad(
                &[(3.3, 4.8), (12.7, 4.8), (11.5, 11.2), (4.5, 11.2)],
                Some((t.indigo_bot, t.slate_bot)),
                Some((t.slate_rim, 0.55)),
            );
            for i in 0..5 {
                c.circle(4.7 + i as f32 * 1.65, 6.7, 0.5, Some(t.gold_top), None);
            }
            for i in 0..4 {
                c.circle(5.5 + i as f32 * 1.65, 9.2, 0.5, Some(t.gold_top), None);
            }
        }
        "printqueue" => {
            // Sleek modern desktop printer with paper tray and status LED
            c.rrect_grad(
                4.0,
                1.2,
                8.0,
                4.6,
                0.75,
                Some((WHITE, t.metal_top)),
                Some((t.metal_rim, 0.65)),
            );
            c.rrect_grad(
                1.0,
                4.6,
                14.0,
                6.8,
                1.65,
                Some((t.slate_top, t.slate_bot)),
                Some((t.slate_rim, 0.75)),
            );
            c.rrect_alpha(2.4, 5.2, 11.2, 0.75, 0.35, WHITE, 45);
            c.circle(12.6, 6.8, 0.72, Some(t.led_green), None);
            c.rrect_grad(
                3.8,
                9.2,
                8.4,
                5.4,
                0.75,
                Some((WHITE, t.metal_top)),
                Some((t.metal_rim, 0.7)),
            );
            c.line(5.4, 11.2, 10.6, 11.2, t.accent_line, 0.85);
            c.line(5.4, 12.9, 9.2, 12.9, t.metal_rim, 0.85);
        }
        "processor" => {
            // Modern multi-core CPU package with gold contacts, graphite substrate, brushed IHS, azure die
            for &pos in &[4.2f32, 6.7, 9.3, 11.8] {
                c.rrect(pos - 0.5, 0.7, 1.0, 2.0, 0.3, Some(t.gold_top), None);
                c.rrect(pos - 0.5, 13.3, 1.0, 2.0, 0.3, Some(t.gold_bot), None);
                c.rrect(0.7, pos - 0.5, 2.0, 1.0, 0.3, Some(t.gold_top), None);
                c.rrect(13.3, pos - 0.5, 2.0, 1.0, 0.3, Some(t.gold_bot), None);
            }
            c.rrect_grad(
                2.3,
                2.3,
                11.4,
                11.4,
                1.5,
                Some((t.slate_top, t.slate_bot)),
                Some((t.slate_rim, 0.75)),
            );
            c.rrect_grad(
                4.4,
                4.4,
                7.2,
                7.2,
                1.05,
                Some((t.metal_top, t.metal_bot)),
                Some((t.metal_rim, 0.55)),
            );
            c.rrect_grad(
                6.2,
                6.2,
                3.6,
                3.6,
                0.6,
                Some((t.accent_top, t.accent_bot)),
                None,
            );
            c.poly_grad(
                &[(3.3, 12.7), (3.3, 11.1), (4.9, 12.7)],
                Some((t.gold_top, t.gold_bot)),
                None,
            );
        }
        "security" => {
            // Sleek heraldic security shield with warm gold padlock
            c.poly_grad(
                &[
                    (8.0, 0.9),
                    (14.2, 2.9),
                    (14.0, 8.2),
                    (12.7, 11.3),
                    (10.5, 13.6),
                    (8.0, 15.1),
                    (5.5, 13.6),
                    (3.3, 11.3),
                    (2.0, 8.2),
                    (1.8, 2.9),
                ],
                Some((t.indigo_top, t.indigo_bot)),
                Some((shade(t.indigo_bot, 0.75), 0.75)),
            );
            c.arc(8.0, 7.2, 1.75, 2.0, 0.0, 180.0, t.gold_top, 1.15);
            c.rrect_grad(
                5.4,
                7.2,
                5.2,
                4.3,
                0.95,
                Some((t.gold_top, t.gold_bot)),
                None,
            );
            c.circle(8.0, 9.3, 0.68, Some(t.indigo_bot), None);
        }
        "softwaredevice" => {
            // Modern rounded software window tile with azure header and crisp code chevrons
            c.rrect_grad(
                1.2,
                1.6,
                13.6,
                12.8,
                1.85,
                Some((t.card_bg_top, t.card_bg_bot)),
                Some((t.metal_rim, 0.75)),
            );
            c.rrect_grad(
                1.4,
                1.8,
                13.2,
                3.2,
                1.4,
                Some((t.accent_top, t.accent_bot)),
                None,
            );
            c.circle(3.3, 3.4, 0.55, Some(WHITE), None);
            c.circle(5.1, 3.4, 0.55, Some((0xc8, 0xea, 0xff)), None);
            c.polyline(&[(6.0, 7.3), (3.8, 9.5), (6.0, 11.7)], t.accent_line, 1.35);
            c.polyline(&[(10.0, 7.3), (12.2, 9.5), (10.0, 11.7)], t.accent_line, 1.35);
            c.line(8.7, 7.0, 7.3, 12.0, t.metal_rim, 1.05);
        }
        "media" => {
            // Modern studio speaker tile + crisp azure musical note
            c.rrect_grad(
                0.9,
                4.4,
                9.0,
                10.2,
                1.8,
                Some((t.slate_top, t.slate_bot)),
                Some((t.slate_rim, 0.75)),
            );
            c.circle_grad(5.4, 10.2, 3.1, Some((t.metal_top, t.metal_bot)), Some((t.metal_rim, 0.55)));
            c.circle(5.4, 10.2, 1.25, Some(t.slate_bot), None);
            c.circle(5.4, 6.2, 0.72, Some(t.accent_top), None);
            // Crisp eighth note
            c.line(12.8, 1.6, 12.8, 10.2, t.accent_line, 1.35);
            c.line(12.8, 1.7, 15.2, 3.1, t.accent_top, 1.5);
            c.ellipse(11.3, 10.3, 1.85, 1.35, Some(t.accent_top), None);
        }
        "scsiadapter" => {
            // Modern PCIe / NVMe storage controller card in rich emerald
            draw_pcie_board(c, 0.9, 3.4, 14.2, 8.2, t.pcb_top, t.pcb_bot, t.pcb_rim, &t);
            c.rrect_grad(
                2.5,
                5.1,
                4.4,
                4.4,
                0.75,
                Some((t.slate_top, t.slate_bot)),
                Some((t.slate_rim, 0.55)),
            );
            c.rrect(8.2, 5.1, 5.4, 1.7, 0.45, Some(t.metal_top), None);
            c.rrect(8.2, 7.8, 5.4, 1.7, 0.45, Some(t.metal_top), None);
            c.circle(12.6, 5.95, 0.45, Some(t.accent_top), None);
            c.circle(12.6, 8.65, 0.45, Some(t.led_green), None);
        }
        "system" => {
            // Modern motherboard / system chipset module
            c.rrect_grad(
                1.3,
                1.3,
                13.4,
                13.4,
                1.9,
                Some((t.metal_top, t.metal_bot)),
                Some((t.metal_rim, 0.8)),
            );
            // Chipset heatsink
            c.rrect_grad(
                3.0,
                3.0,
                5.6,
                5.6,
                0.95,
                Some((t.slate_top, t.slate_bot)),
                Some((t.slate_rim, 0.6)),
            );
            c.line(4.1, 7.4, 7.4, 4.1, t.accent_top, 1.0);
            // Bus/memory slots on right
            c.rrect(10.1, 3.1, 1.3, 6.4, 0.45, Some(t.slate_top), None);
            c.rrect(12.0, 3.1, 1.3, 6.4, 0.45, Some(t.slate_top), None);
            // Gold trace lines + emerald status indicator
            c.line(3.2, 10.6, 12.8, 10.6, t.gold_bot, 0.85);
            c.rrect(3.1, 11.8, 3.4, 1.35, 0.55, Some(t.led_green), None);
            c.rrect(8.2, 11.8, 4.6, 1.35, 0.55, Some(t.slate_top), None);
        }
        "usb" | "usbdevice" | "usbhub" | "usbdev" => {
            let ink = pal.usb_ink;
            if key == "usbhub" {
                c.line(8.0, 2.8, 8.0, 11.6, ink, 1.3);
                c.polyline(&[(8.0, 9.6), (4.0, 7.5), (4.0, 5.8)], ink, 1.2);
                c.polyline(&[(8.0, 8.3), (12.0, 6.2), (12.0, 4.8)], ink, 1.2);
                c.poly_grad(&[(8.0, 0.7), (10.0, 3.3), (6.0, 3.3)], Some((ink, ink)), None);
                c.circle(4.0, 5.3, 1.35, Some(ink), None);
                c.rrect(10.8, 3.5, 2.4, 2.4, 0.5, Some(ink), None);
                // Sleek modern hub bar with 3 ports
                c.rrect_grad(
                    1.8,
                    11.5,
                    12.4,
                    3.6,
                    1.25,
                    Some((t.accent_top, t.accent_bot)),
                    Some((t.indigo_bot, 0.6)),
                );
                for &px in &[4.6f32, 8.0, 11.4] {
                    c.circle(px, 13.3, 0.65, Some(WHITE), None);
                }
            } else {
                c.line(8.0, 3.0, 8.0, 12.8, ink, 1.35);
                c.polyline(&[(8.0, 10.6), (3.8, 8.2), (3.8, 6.2)], ink, 1.25);
                c.polyline(&[(8.0, 9.0), (12.2, 6.6), (12.2, 5.0)], ink, 1.25);
                c.poly_grad(&[(8.0, 0.8), (10.1, 3.6), (5.9, 3.6)], Some((ink, ink)), None);
                c.circle(3.8, 5.7, 1.45, Some(ink), None);
                c.rrect(10.85, 3.55, 2.7, 2.7, 0.55, Some(ink), None);
                if matches!(key, "usbdev" | "usbdevice") {
                    c.circle_grad(
                        8.0,
                        13.3,
                        1.8,
                        Some((t.accent_top, t.accent_bot)),
                        Some((ink, 0.45)),
                    );
                } else {
                    c.circle(8.0, 13.3, 1.8, Some(ink), None);
                }
            }
        }
        _ => {
            c.rrect_grad(
                1.8,
                1.8,
                12.4,
                12.4,
                2.0,
                Some((t.metal_top, t.metal_bot)),
                Some((t.metal_rim, 0.8)),
            );
            c.rrect(5.0, 5.0, 6.0, 6.0, 1.0, Some(t.slate_top), None);
        }
    }
}

fn draw_badge(c: &mut Canvas16, badge: Badge, pal: &Palette) {
    let t = IconTones::from_pal(pal);
    match badge {
        Badge::None => {}
        Badge::Warning => {
            // Crisp theme-aware halo + smooth rounded amber-gold warning triangle
            c.rounded_tri(
                (1.7, 14.3),
                (5.0, 8.6),
                (8.3, 14.3),
                1.15,
                Some((t.badge_halo, t.badge_halo)),
                None,
            );
            c.rounded_tri(
                (1.7, 14.3),
                (5.0, 8.6),
                (8.3, 14.3),
                0.75,
                Some((t.amber_top, t.amber_bot)),
                Some((t.amber_rim, 0.65)),
            );
            c.line(5.0, 10.1, 5.0, 12.1, INK_DARK, 1.05);
            c.circle(5.0, 13.95, 0.58, Some(INK_DARK), None);
        }
        Badge::Disabled => {
            // Crisp contrast halo + slate-gray badge with vivid crimson ring & sharp white down-arrow
            c.circle(11.8, 11.8, 4.15, Some(t.badge_halo), None);
            c.circle_grad(
                11.8,
                11.8,
                3.65,
                Some(((0x4c, 0x55, 0x62), (0x2c, 0x33, 0x3e))),
                Some((t.coral_red, 0.68)),
            );
            c.line(11.8, 9.75, 11.8, 13.35, WHITE, 1.15);
            c.polyline(&[(10.0, 11.9), (11.8, 13.7), (13.6, 11.9)], WHITE, 1.15);
        }
    }
}

fn draw_toolbar_glyph(c: &mut Canvas16, key: &str, enabled: bool, pal: &Palette) {
    let t = IconTones::from_pal(pal);
    let col = if enabled { pal.glyph } else { pal.glyph_off };
    let blue = if enabled { pal.glyph_blue } else { pal.glyph_blue_off };
    match key {
        "back" | "forward" => {
            if key == "back" {
                c.line(3.2, 8.0, 13.2, 8.0, blue, 1.55);
                c.polyline(&[(7.6, 3.6), (3.0, 8.0), (7.6, 12.4)], blue, 1.55);
            } else {
                c.line(2.8, 8.0, 12.8, 8.0, blue, 1.55);
                c.polyline(&[(8.4, 3.6), (13.0, 8.0), (8.4, 12.4)], blue, 1.55);
            }
        }
        "properties" => {
            let paper = if enabled { pal.glyph_paper } else { pal.glyph_paper_off };
            c.rrect(2.2, 1.4, 11.6, 13.2, 1.65, Some(paper), Some((col, 1.1)));
            let accent = if enabled { blue } else { col };
            c.rrect(4.2, 3.8, 7.6, 1.3, 0.55, Some(accent), None);
            c.rrect(4.2, 6.6, 6.2, 1.1, 0.45, Some(col), None);
            c.rrect(4.2, 9.1, 7.4, 1.1, 0.45, Some(col), None);
            c.rrect(4.2, 11.6, 4.8, 1.1, 0.45, Some(col), None);
        }
        "help" => {
            c.circle(8.0, 8.0, 6.4, None, Some((blue, 1.3)));
            c.cubic((5.8, 6.1), (5.8, 3.8), (10.2, 3.8), (10.2, 6.0), blue, 1.35);
            c.cubic((10.2, 6.0), (10.2, 7.7), (8.0, 7.7), (8.0, 9.5), blue, 1.35);
            c.circle(8.0, 11.75, 0.8, Some(blue), None);
        }
        "scan" => {
            // Modern slim display + sleek magnifying glass overlay
            draw_display_panel(c, 0.7, 1.1, 10.6, 7.8, false, &t);
            c.rrect(4.8, 8.9, 2.4, 1.4, 0.3, Some(t.metal_bot), None);
            c.rrect(3.2, 10.1, 5.6, 0.95, 0.45, Some(t.metal_rim), None);
            // Magnifying glass with crisp backing halo
            c.circle_alpha(10.8, 10.2, 3.5, t.badge_halo, 210);
            c.circle_alpha(10.8, 10.2, 2.5, t.accent_top, 55);
            c.circle(10.8, 10.2, 2.85, None, Some((blue, 1.35)));
            c.line(12.95, 12.35, 15.0, 14.4, blue, 1.65);
        }
        "update" => {
            // Rounded hardware tile + crisp upward update arrow
            c.rrect(1.4, 4.4, 9.4, 9.6, 1.55, Some(pal.glyph_box), Some((col, 0.95)));
            c.line(3.4, 7.6, 7.4, 7.6, col, 0.9);
            c.line(3.4, 10.4, 6.2, 10.4, col, 0.9);
            let arrow = if enabled { pal.glyph_green } else { pal.glyph_blue_off };
            c.circle(11.6, 5.2, 3.75, Some(t.badge_halo), None);
            c.circle(11.6, 5.2, 3.35, Some(arrow), None);
            c.line(11.6, 3.5, 11.6, 6.9, pal.glyph_mark, 1.2);
            c.polyline(&[(9.9, 5.1), (11.6, 3.3), (13.3, 5.1)], pal.glyph_mark, 1.2);
        }
        "disable" => {
            c.rrect(1.3, 2.4, 10.0, 9.2, 1.55, Some(pal.glyph_box), Some((col, 0.95)));
            c.line(3.3, 5.6, 8.6, 5.6, col, 0.9);
            let disc = if enabled { pal.glyph_grey } else { pal.glyph_grey_off };
            c.circle(11.6, 11.6, 4.15, Some(t.badge_halo), None);
            c.circle(11.6, 11.6, 3.7, Some(disc), None);
            c.line(11.6, 9.65, 11.6, 13.25, pal.glyph_mark, 1.2);
            c.polyline(&[(9.9, 11.75), (11.6, 13.55), (13.3, 11.75)], pal.glyph_mark, 1.2);
        }
        "enable" => {
            c.rrect(1.3, 2.4, 10.0, 9.2, 1.55, Some(pal.glyph_box), Some((col, 0.95)));
            c.line(3.3, 5.6, 8.6, 5.6, col, 0.9);
            let disc = if enabled { pal.glyph_green } else { pal.glyph_grey_off };
            c.circle(11.6, 11.6, 4.15, Some(t.badge_halo), None);
            c.circle(11.6, 11.6, 3.7, Some(disc), None);
            c.line(11.6, 9.95, 11.6, 13.55, pal.glyph_mark, 1.2);
            c.polyline(&[(9.9, 11.45), (11.6, 9.65), (13.3, 11.45)], pal.glyph_mark, 1.2);
        }
        "uninstall" => {
            c.rrect(1.3, 2.4, 10.0, 9.2, 1.55, Some(pal.glyph_box), Some((col, 0.95)));
            c.line(3.3, 5.6, 8.6, 5.6, col, 0.9);
            let disc = if enabled { pal.glyph_red } else { pal.glyph_grey_off };
            let mark = if enabled { WHITE } else { pal.glyph_mark };
            c.circle(11.6, 11.6, 4.15, Some(t.badge_halo), None);
            c.circle(11.6, 11.6, 3.7, Some(disc), None);
            c.line(10.0, 10.0, 13.2, 13.2, mark, 1.3);
            c.line(13.2, 10.0, 10.0, 13.2, mark, 1.3);
        }
        "warning_big" => {
            c.rounded_tri(
                (2.2, 13.4),
                (8.0, 2.6),
                (13.8, 13.4),
                1.35,
                Some((t.amber_top, t.amber_bot)),
                Some((t.amber_rim, 0.8)),
            );
            c.line(8.0, 5.5, 8.0, 9.5, INK_DARK, 1.75);
            c.circle(8.0, 12.1, 0.98, Some(INK_DARK), None);
        }
        "question_big" => {
            c.circle_grad(
                8.0,
                8.0,
                6.8,
                Some((t.accent_top, t.accent_bot)),
                Some((t.indigo_bot, 0.75)),
            );
            c.arc(8.0, 8.0, 5.7, 5.7, 35.0, 110.0, (0xa8, 0xdf, 0xff), 0.55);
            c.cubic((5.6, 6.1), (5.6, 3.6), (10.4, 3.6), (10.4, 6.0), WHITE, 1.65);
            c.cubic((10.4, 6.0), (10.4, 7.8), (8.0, 7.8), (8.0, 9.6), WHITE, 1.65);
            c.circle(8.0, 12.0, 0.95, Some(WHITE), None);
        }
        _ => {}
    }
}

fn draw_chevron(c: &mut Canvas16, open: bool, color: Rgb) {
    if open {
        c.polyline(&[(4.2, 6.2), (8.0, 10.0), (11.8, 6.2)], color, 1.35);
    } else {
        c.polyline(&[(6.2, 4.2), (10.0, 8.0), (6.2, 11.8)], color, 1.35);
    }
}

type DeviceIconKey = (String, u32, Badge, bool, bool, Rgb);
type ToolIconKey = (String, u32, bool, bool, Rgb);
type ChevronIconKey = (bool, u32, bool, Rgb);

#[derive(Default)]
pub struct IconCache {
    devices: HashMap<DeviceIconKey, IconBuf>,
    tools: HashMap<ToolIconKey, IconBuf>,
    chevrons: HashMap<ChevronIconKey, IconBuf>,
}

impl IconCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.devices.clear();
        self.tools.clear();
        self.chevrons.clear();
    }

    pub fn device(
        &mut self,
        key: &str,
        size: u32,
        badge: Badge,
        ghost: bool,
        pal: &Palette,
    ) -> &IconBuf {
        let k = (key.to_string(), size, badge, ghost, pal.light, pal.accent);
        self.devices.entry(k).or_insert_with(|| {
            let mut c = Canvas16::new(size);
            draw_device_key(&mut c, key, pal);
            draw_badge(&mut c, badge, pal);
            c.finish(ghost)
        })
    }

    pub fn tool(&mut self, key: &str, size: u32, enabled: bool, pal: &Palette) -> &IconBuf {
        let k = (key.to_string(), size, enabled, pal.light, pal.accent);
        self.tools.entry(k).or_insert_with(|| {
            let mut c = Canvas16::new(size);
            draw_toolbar_glyph(&mut c, key, enabled, pal);
            c.finish(false)
        })
    }

    pub fn chevron(&mut self, open: bool, size: u32, pal: &Palette) -> &IconBuf {
        let k = (open, size, pal.light, pal.chevron);
        self.chevrons.entry(k).or_insert_with(|| {
            let mut c = Canvas16::new(size);
            draw_chevron(&mut c, open, pal.chevron);
            c.finish(false)
        })
    }
}
