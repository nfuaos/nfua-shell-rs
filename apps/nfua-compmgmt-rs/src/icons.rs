//! 1:1 vector-drawn console tree node icons and toolbar glyphs matching `nfua-compmgmt/icons.py`.
//!
//! Renders crisp anti-aliased RGBA8 `IconPixmap`s at any scale (`16*scale`, `32*scale`, etc.)
//! with caching keyed by `(name, size, light, disabled)` plus base64 PNG decoding for icons
//! exported by hosted snap-ins.

use std::collections::HashMap;
use std::f32::consts::PI;

use nfua_common_rs::icon_loader::{self, IconPixmap};

use crate::theme_mmc::{MmcPalette, Rgb};

#[derive(Debug, Default)]
pub struct MmcIcons {
    cache: HashMap<(String, u32, bool, Rgb, Rgb, bool), IconPixmap>,
    b64_cache: HashMap<(String, u32), Option<IconPixmap>>,
}

impl MmcIcons {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.cache.clear();
    }

    pub fn get(&mut self, name: &str, size: u32, pal: &MmcPalette, disabled: bool) -> &IconPixmap {
        let sz = size.max(8);
        let key = (name.to_string(), sz, pal.light, pal.glyph, pal.accent, disabled);
        self.cache.entry(key).or_insert_with(|| {
            let mut pix = render_icon(name, sz, pal);
            if disabled {
                desaturate_disabled(&mut pix);
            }
            pix
        })
    }

    pub fn decode_b64(&mut self, b64: &str, size: u32) -> Option<&IconPixmap> {
        if b64.is_empty() {
            return None;
        }
        let key = (b64.to_string(), size.max(8));
        self.b64_cache
            .entry(key)
            .or_insert_with(|| {
                let bytes = decode_base64(b64)?;
                icon_loader::decode_png_bytes(&bytes, size.max(8))
            })
            .as_ref()
    }
}

fn desaturate_disabled(pix: &mut IconPixmap) {
    for ch in pix.rgba.as_chunks_mut::<4>().0 {
        let a = ch[3];
        if a > 0 {
            let v = (0.3 * ch[0] as f32 + 0.59 * ch[1] as f32 + 0.11 * ch[2] as f32) as i32;
            let g = (128 + (v - 128) / 2).clamp(0, 255) as u8;
            ch[0] = g;
            ch[1] = g;
            ch[2] = g;
            ch[3] = ((a as u16 / 2) + 40).min(255) as u8;
        }
    }
}

/// Minimal standard RFC 4648 base64 decoder for hosted snap-in PNG icons.
pub fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u32;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\r' | b'\n' | b' ' | b'\t' => continue,
            _ => return None,
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

struct Canvas {
    w: usize,
    h: usize,
    rgba: Vec<u8>,
}

impl Canvas {
    fn new(size: u32) -> Self {
        let s = size as usize;
        Self {
            w: s,
            h: s,
            rgba: vec![0u8; s * s * 4],
        }
    }

    fn blend_px(&mut self, x: i32, y: i32, rgb: Rgb, alpha: f32) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 {
            return;
        }
        let a = alpha.clamp(0.0, 1.0);
        if a <= 0.001 {
            return;
        }
        let i = (y as usize * self.w + x as usize) * 4;
        let da = self.rgba[i + 3] as f32 / 255.0;
        let out_a = a + da * (1.0 - a);
        if out_a <= 0.001 {
            return;
        }
        let inv = 1.0 - a;
        let dr = self.rgba[i] as f32;
        let dg = self.rgba[i + 1] as f32;
        let db = self.rgba[i + 2] as f32;
        self.rgba[i] = ((rgb.0 as f32 * a + dr * da * inv) / out_a)
            .round()
            .clamp(0.0, 255.0) as u8;
        self.rgba[i + 1] = ((rgb.1 as f32 * a + dg * da * inv) / out_a)
            .round()
            .clamp(0.0, 255.0) as u8;
        self.rgba[i + 2] = ((rgb.2 as f32 * a + db * da * inv) / out_a)
            .round()
            .clamp(0.0, 255.0) as u8;
        self.rgba[i + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    }

    fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, rgb: Rgb) {
        let x0 = x.floor() as i32;
        let y0 = y.floor() as i32;
        let x1 = (x + w).ceil() as i32;
        let y1 = (y + h).ceil() as i32;
        for py in y0..y1 {
            let cy = ((py as f32 + 1.0).min(y + h) - (py as f32).max(y)).clamp(0.0, 1.0);
            if cy <= 0.0 {
                continue;
            }
            for px in x0..x1 {
                let cx = ((px as f32 + 1.0).min(x + w) - (px as f32).max(x)).clamp(0.0, 1.0);
                if cx > 0.0 {
                    self.blend_px(px, py, rgb, cx * cy);
                }
            }
        }
    }

    fn stroke_rect(&mut self, x: f32, y: f32, w: f32, h: f32, lw: f32, rgb: Rgb) {
        let half = lw * 0.5;
        self.fill_rect(x - half, y - half, w + lw, lw, rgb);
        self.fill_rect(x - half, y + h - half, w + lw, lw, rgb);
        self.fill_rect(x - half, y + half, lw, (h - lw).max(0.0), rgb);
        self.fill_rect(x + w - half, y + half, lw, (h - lw).max(0.0), rgb);
    }

    fn fill_rounded_rect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, rgb: Rgb) {
        let r = r.min(w * 0.5).min(h * 0.5);
        let x0 = (x - 1.0).floor() as i32;
        let y0 = (y - 1.0).floor() as i32;
        let x1 = (x + w + 1.0).ceil() as i32;
        let y1 = (y + h + 1.0).ceil() as i32;
        let cx0 = x + r;
        let cy0 = y + r;
        let cx1 = x + w - r;
        let cy1 = y + h - r;
        for py in y0..y1 {
            for px in x0..x1 {
                let fx = px as f32 + 0.5;
                let fy = py as f32 + 0.5;
                let dx = if fx < cx0 {
                    cx0 - fx
                } else if fx > cx1 {
                    fx - cx1
                } else {
                    0.0
                };
                let dy = if fy < cy0 {
                    cy0 - fy
                } else if fy > cy1 {
                    fy - cy1
                } else {
                    0.0
                };
                let dist = if dx > 0.0 && dy > 0.0 {
                    (dx * dx + dy * dy).sqrt() - r
                } else {
                    let ox = (x - fx).max(fx - (x + w));
                    let oy = (y - fy).max(fy - (y + h));
                    ox.max(oy)
                };
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_px(px, py, rgb, cov);
                }
            }
        }
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, rgb: Rgb) {
        let x0 = (cx - r - 1.5).floor() as i32;
        let y0 = (cy - r - 1.5).floor() as i32;
        let x1 = (cx + r + 1.5).ceil() as i32;
        let y1 = (cy + r + 1.5).ceil() as i32;
        for py in y0..y1 {
            for px in x0..x1 {
                let d = ((px as f32 + 0.5 - cx).hypot(py as f32 + 0.5 - cy)) - r;
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_px(px, py, rgb, cov);
                }
            }
        }
    }

    fn stroke_circle(&mut self, cx: f32, cy: f32, r: f32, lw: f32, rgb: Rgb) {
        let half = lw * 0.5;
        let x0 = (cx - r - half - 1.5).floor() as i32;
        let y0 = (cy - r - half - 1.5).floor() as i32;
        let x1 = (cx + r + half + 1.5).ceil() as i32;
        let y1 = (cy + r + half + 1.5).ceil() as i32;
        for py in y0..y1 {
            for px in x0..x1 {
                let d = ((px as f32 + 0.5 - cx).hypot(py as f32 + 0.5 - cy) - r).abs() - half;
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_px(px, py, rgb, cov);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_arc(
        &mut self,
        cx: f32,
        cy: f32,
        r: f32,
        start_deg: f32,
        span_deg: f32,
        lw: f32,
        rgb: Rgb,
    ) {
        let half = lw * 0.5;
        let x0 = (cx - r - half - 1.5).floor() as i32;
        let y0 = (cy - r - half - 1.5).floor() as i32;
        let x1 = (cx + r + half + 1.5).ceil() as i32;
        let y1 = (cy + r + half + 1.5).ceil() as i32;
        for py in y0..y1 {
            for px in x0..x1 {
                let dx = px as f32 + 0.5 - cx;
                let dy = py as f32 + 0.5 - cy;
                let dist_r = (dx.hypot(dy) - r).abs() - half;
                let cov = (0.5 - dist_r).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }
                // Qt angles: 0 deg = 3 o'clock, counter-clockwise positive
                let mut deg = (-dy).atan2(dx).to_degrees();
                if deg < 0.0 {
                    deg += 360.0;
                }
                let mut rel = deg - start_deg;
                while rel < 0.0 {
                    rel += 360.0;
                }
                while rel >= 360.0 {
                    rel -= 360.0;
                }
                if rel <= span_deg {
                    self.blend_px(px, py, rgb, cov);
                }
            }
        }
    }

    fn fill_pie(&mut self, cx: f32, cy: f32, r: f32, start_deg: f32, span_deg: f32, rgb: Rgb) {
        let x0 = (cx - r - 1.5).floor() as i32;
        let y0 = (cy - r - 1.5).floor() as i32;
        let x1 = (cx + r + 1.5).ceil() as i32;
        let y1 = (cy + r + 1.5).ceil() as i32;
        for py in y0..y1 {
            for px in x0..x1 {
                let dx = px as f32 + 0.5 - cx;
                let dy = py as f32 + 0.5 - cy;
                let d = dx.hypot(dy) - r;
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }
                let mut deg = (-dy).atan2(dx).to_degrees();
                if deg < 0.0 {
                    deg += 360.0;
                }
                let mut rel = deg - start_deg;
                while rel < 0.0 {
                    rel += 360.0;
                }
                while rel >= 360.0 {
                    rel -= 360.0;
                }
                if rel <= span_deg {
                    self.blend_px(px, py, rgb, cov);
                }
            }
        }
    }

    fn draw_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, lw: f32, rgb: Rgb) {
        let half = lw * 0.5;
        let min_x = (x0.min(x1) - half - 1.5).floor() as i32;
        let max_x = (x0.max(x1) + half + 1.5).ceil() as i32;
        let min_y = (y0.min(y1) - half - 1.5).floor() as i32;
        let max_y = (y0.max(y1) + half + 1.5).ceil() as i32;
        let vx = x1 - x0;
        let vy = y1 - y0;
        let len2 = vx * vx + vy * vy;
        for py in min_y..max_y {
            for px in min_x..max_x {
                let fx = px as f32 + 0.5;
                let fy = py as f32 + 0.5;
                let t = if len2 > 1e-6 {
                    (((fx - x0) * vx + (fy - y0) * vy) / len2).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let proj_x = x0 + t * vx;
                let proj_y = y0 + t * vy;
                let d = (fx - proj_x).hypot(fy - proj_y) - half;
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_px(px, py, rgb, cov);
                }
            }
        }
    }

    fn fill_polygon(&mut self, pts: &[(f32, f32)], rgb: Rgb) {
        if pts.len() < 3 {
            return;
        }
        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_y = f32::MIN;
        for &(px, py) in pts {
            min_x = min_x.min(px);
            min_y = min_y.min(py);
            max_x = max_x.max(px);
            max_y = max_y.max(py);
        }
        let x0 = (min_x - 1.0).floor() as i32;
        let y0 = (min_y - 1.0).floor() as i32;
        let x1 = (max_x + 1.0).ceil() as i32;
        let y1 = (max_y + 1.0).ceil() as i32;

        // 4x4 subpixel supersampling for crisp edges
        const OFFSETS: [f32; 4] = [0.125, 0.375, 0.625, 0.875];
        for py in y0..y1 {
            for px in x0..x1 {
                let mut hits = 0u32;
                for &oy in &OFFSETS {
                    let sy = py as f32 + oy;
                    for &ox in &OFFSETS {
                        let sx = px as f32 + ox;
                        if point_in_poly(sx, sy, pts) {
                            hits += 1;
                        }
                    }
                }
                if hits > 0 {
                    self.blend_px(px, py, rgb, hits as f32 / 16.0);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_gear(
        &mut self,
        cx: f32,
        cy: f32,
        r: f32,
        fill: Rgb,
        edge: Rgb,
        teeth: usize,
        turn: f32,
        lw: f32,
    ) {
        let r_out = r;
        let r_in = r * 0.78;
        let r_hole = r * 0.36;
        let n = teeth * 4;
        let mut pts = Vec::with_capacity(n);
        for k in 0..n {
            let a = turn + 2.0 * PI * (k as f32) / (n as f32);
            let rad = if k % 4 == 1 || k % 4 == 2 { r_out } else { r_in };
            pts.push((cx + a.cos() * rad, cy + a.sin() * rad));
        }

        // Rasterize gear body minus center hole
        let x0 = (cx - r_out - lw - 1.0).floor() as i32;
        let y0 = (cy - r_out - lw - 1.0).floor() as i32;
        let x1 = (cx + r_out + lw + 1.0).ceil() as i32;
        let y1 = (cy + r_out + lw + 1.0).ceil() as i32;
        const OFFSETS: [f32; 4] = [0.125, 0.375, 0.625, 0.875];
        for py in y0..y1 {
            for px in x0..x1 {
                let mut hits = 0u32;
                for &oy in &OFFSETS {
                    let sy = py as f32 + oy;
                    for &ox in &OFFSETS {
                        let sx = px as f32 + ox;
                        let dh = (sx - cx).hypot(sy - cy);
                        if dh >= r_hole && point_in_poly(sx, sy, &pts) {
                            hits += 1;
                        }
                    }
                }
                if hits > 0 {
                    self.blend_px(px, py, fill, hits as f32 / 16.0);
                }
            }
        }
        // Outline teeth and hole
        for i in 0..pts.len() {
            let (ax, ay) = pts[i];
            let (bx, by) = pts[(i + 1) % pts.len()];
            self.draw_line(ax, ay, bx, by, lw, edge);
        }
        self.stroke_circle(cx, cy, r_hole, lw, edge);
    }
}

fn point_in_poly(x: f32, y: f32, pts: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let mut j = pts.len() - 1;
    for i in 0..pts.len() {
        let (xi, yi) = pts[i];
        let (xj, yj) = pts[j];
        if ((yi > y) != (yj > y)) && (x < (xj - xi) * (y - yi) / (yj - yi + 1e-9) + xi) {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn draw_monitor(c: &mut Canvas, u: f32, p: &MmcPalette, x: f32, y: f32, w: f32, h: f32) {
    c.fill_rect(x * u, y * u, w * u, h * u, p.case_col);
    c.stroke_rect(x * u, y * u, w * u, h * u, (0.8 * u).max(1.0), p.case_dark);
    c.fill_rect(
        (x + 1.2) * u,
        (y + 1.2) * u,
        (w - 2.4) * u,
        (h - 2.4) * u,
        p.screen,
    );
    c.fill_polygon(
        &[
            ((x + 1.2) * u, (y + 1.2) * u),
            ((x + w * 0.55) * u, (y + 1.2) * u),
            ((x + 1.2) * u, (y + h * 0.6) * u),
        ],
        p.screen_glow,
    );
    c.fill_rect(
        (x + w * 0.5 - 1.5) * u,
        (y + h) * u,
        3.0 * u,
        1.6 * u,
        p.case_dark,
    );
    c.fill_rect(
        (x + w * 0.5 - 4.0) * u,
        (y + h + 1.6) * u,
        8.0 * u,
        1.2 * u,
        p.case_dark,
    );
}

fn draw_person(c: &mut Canvas, u: f32, p: &MmcPalette, cx: f32, top: f32, k: f32, main: bool) {
    let col = if main { p.person } else { p.person_dark };
    c.fill_circle(cx * u, (top + 2.6 * k) * u, 2.5 * k * u, col);
    c.fill_rounded_rect(
        (cx - 4.0 * k) * u,
        (top + 5.6 * k) * u,
        8.0 * k * u,
        5.0 * k * u,
        2.4 * k * u,
        col,
    );
}

fn draw_folder(c: &mut Canvas, u: f32, p: &MmcPalette) {
    let lw = (0.7 * u).max(1.0);
    c.fill_rect(1.5 * u, 3.0 * u, 6.0 * u, 2.5 * u, p.folder_dark);
    c.stroke_rect(1.5 * u, 3.0 * u, 6.0 * u, 2.5 * u, lw, p.folder_dark);
    c.fill_rect(1.5 * u, 4.5 * u, 13.0 * u, 9.5 * u, p.folder);
    c.stroke_rect(1.5 * u, 4.5 * u, 13.0 * u, 9.5 * u, lw, p.folder_dark);
}

fn draw_disk(c: &mut Canvas, u: f32, p: &MmcPalette, y: f32) {
    let lw = (0.8 * u).max(1.0);
    c.fill_rect(1.5 * u, y * u, 13.0 * u, 6.0 * u, p.disk);
    c.stroke_rect(1.5 * u, y * u, 13.0 * u, 6.0 * u, lw, p.disk_dark);
    c.fill_rect(11.0 * u, (y + 3.6) * u, 2.0 * u, 1.2 * u, p.green);
    c.fill_rect(3.0 * u, (y + 3.8) * u, 6.0 * u, 0.8 * u, p.disk_dark);
}

pub fn render_icon(name: &str, size: u32, p: &MmcPalette) -> IconPixmap {
    let mut c = Canvas::new(size);
    let u = size as f32 / 16.0;

    match name {
        // Console tree node icons
        "computer" | "app" | "root" => {
            draw_monitor(&mut c, u, p, 1.0, 1.5, 14.0, 9.5);
            c.draw_gear(
                12.0 * u,
                11.0 * u,
                3.5 * u,
                p.gear,
                p.gear_dark,
                8,
                0.1,
                (0.7 * u).max(1.0),
            );
        }
        "tools" => {
            let lw = (0.8 * u).max(1.0);
            c.stroke_rect(5.5 * u, 2.5 * u, 5.0 * u, 3.0 * u, lw, p.case_dark);
            c.fill_rect(1.5 * u, 5.0 * u, 13.0 * u, 9.0 * u, (0xc0, 0x39, 0x2b));
            c.stroke_rect(1.5 * u, 5.0 * u, 13.0 * u, 9.0 * u, lw, p.case_dark);
            c.fill_rect(1.5 * u, 8.5 * u, 13.0 * u, 1.4 * u, (0x8e, 0x2a, 0x20));
            c.fill_rect(7.0 * u, 8.0 * u, 2.0 * u, 2.4 * u, p.disk);
        }
        "taskschd" => {
            let lw = (0.8 * u).max(1.0);
            c.fill_rect(1.5 * u, 2.5 * u, 10.0 * u, 11.0 * u, p.paper);
            c.stroke_rect(1.5 * u, 2.5 * u, 10.0 * u, 11.0 * u, lw, p.paper_line);
            c.fill_rect(1.5 * u, 2.5 * u, 10.0 * u, 2.5 * u, p.red);
            c.fill_circle(10.5 * u, 10.5 * u, 4.5 * u, p.paper);
            c.stroke_circle(10.5 * u, 10.5 * u, 4.5 * u, (0.9 * u).max(1.0), p.blue);
            c.draw_line(
                10.5 * u,
                10.5 * u,
                10.5 * u,
                7.5 * u,
                (0.9 * u).max(1.0),
                p.blue,
            );
            c.draw_line(
                10.5 * u,
                10.5 * u,
                12.8 * u,
                11.5 * u,
                (0.9 * u).max(1.0),
                p.blue,
            );
        }
        "eventvwr" => {
            let lw = (0.8 * u).max(1.0);
            c.fill_rect(1.5 * u, 1.5 * u, 10.0 * u, 13.0 * u, p.paper);
            c.stroke_rect(1.5 * u, 1.5 * u, 10.0 * u, 13.0 * u, lw, p.paper_line);
            for i in 0..4 {
                let yy = (4.5 + 2.4 * i as f32) * u;
                c.draw_line(3.5 * u, yy, 9.5 * u, yy, lw, p.glyph_dim);
            }
            c.fill_polygon(
                &[
                    (11.5 * u, 7.0 * u),
                    (15.5 * u, 14.5 * u),
                    (7.5 * u, 14.5 * u),
                ],
                (0xf2, 0xc6, 0x00),
            );
            c.fill_rect(11.0 * u, 9.5 * u, 1.0 * u, 3.0 * u, (0, 0, 0));
            c.fill_rect(11.0 * u, 13.0 * u, 1.0 * u, 1.0 * u, (0, 0, 0));
        }
        "fsmgmt" => {
            draw_folder(&mut c, u, p);
            draw_person(&mut c, u, p, 11.5, 7.5, 0.6, true);
        }
        "lusrmgr" | "groups" | "group" => {
            draw_person(&mut c, u, p, 10.5, 2.0, 0.95, false);
            draw_person(&mut c, u, p, 6.0, 4.0, 1.05, true);
        }
        "users" | "user" => {
            draw_person(&mut c, u, p, 8.0, 2.5, 1.2, true);
        }
        "perfmon" => {
            let lw = (0.8 * u).max(1.0);
            c.fill_rect(1.5 * u, 2.5 * u, 13.0 * u, 11.0 * u, p.paper);
            c.stroke_rect(1.5 * u, 2.5 * u, 13.0 * u, 11.0 * u, lw, p.paper_line);
            let pts = [
                (3.0, 11.0),
                (5.5, 8.0),
                (7.5, 9.5),
                (10.0, 5.0),
                (13.0, 6.5),
            ];
            let clw = (1.4 * u).max(1.2);
            for w in pts.windows(2) {
                c.draw_line(
                    w[0].0 * u,
                    w[0].1 * u,
                    w[1].0 * u,
                    w[1].1 * u,
                    clw,
                    p.chart,
                );
            }
        }
        "devmgmt" => {
            draw_monitor(&mut c, u, p, 1.0, 1.5, 11.0, 8.0);
            let lw = (0.7 * u).max(1.0);
            c.fill_rect(9.0 * u, 8.5 * u, 6.0 * u, 6.0 * u, (0x3c, 0x3c, 0x3c));
            c.stroke_rect(9.0 * u, 8.5 * u, 6.0 * u, 6.0 * u, lw, p.case_dark);
            let plw = (0.6 * u).max(1.0);
            for i in 0..3 {
                let x = (10.0 + 2.0 * i as f32) * u;
                c.draw_line(x, 7.6 * u, x, 8.5 * u, plw, (0xe6, 0xe6, 0xe6));
                c.draw_line(x, 14.5 * u, x, 15.4 * u, plw, (0xe6, 0xe6, 0xe6));
            }
        }
        "storage" => {
            draw_disk(&mut c, u, p, 2.5);
            draw_disk(&mut c, u, p, 8.5);
        }
        "diskmgmt" => {
            draw_disk(&mut c, u, p, 5.0);
            c.fill_pie(11.5 * u, 4.5 * u, 3.5 * u, 90.0, 270.0, p.blue);
        }
        "servicesapps" => {
            let lw = (0.8 * u).max(1.0);
            c.fill_rect(1.5 * u, 2.5 * u, 11.0 * u, 9.0 * u, p.paper);
            c.stroke_rect(1.5 * u, 2.5 * u, 11.0 * u, 9.0 * u, lw, p.case_dark);
            c.fill_rect(1.5 * u, 2.5 * u, 11.0 * u, 2.0 * u, p.blue);
            c.draw_gear(11.0 * u, 11.0 * u, 4.5 * u, p.gear, p.gear_dark, 8, 0.1, lw);
        }
        "services" => {
            let lw = (0.8 * u).max(1.0);
            c.draw_gear(6.2 * u, 6.2 * u, 5.5 * u, p.gear, p.gear_dark, 9, 0.12, lw);
            c.draw_gear(
                11.5 * u,
                11.5 * u,
                4.0 * u,
                (0x2f, 0x7e, 0xd8),
                (0x1b, 0x4f, 0x8a),
                7,
                0.3,
                lw,
            );
        }
        "msinfo" => {
            // Monitor with a blue "i" info badge.
            draw_monitor(&mut c, u, p, 1.0, 1.5, 11.0, 8.0);
            let lw = (0.7 * u).max(1.0);
            c.fill_circle(11.5 * u, 11.5 * u, 4.0 * u, (0x2f, 0x7e, 0xd8));
            c.stroke_circle(11.5 * u, 11.5 * u, 4.0 * u, lw, (0x1b, 0x4f, 0x8a));
            c.fill_circle(11.5 * u, 9.3 * u, 0.75 * u, (0xff, 0xff, 0xff));
            c.fill_rect(10.85 * u, 10.6 * u, 1.3 * u, 3.6 * u, (0xff, 0xff, 0xff));
        }
        "folder" => {
            draw_folder(&mut c, u, p);
        }

        // Toolbar glyphs
        "back" => {
            c.fill_polygon(
                &[(3.0 * u, 8.0 * u), (9.0 * u, 3.0 * u), (9.0 * u, 13.0 * u)],
                p.glyph,
            );
            c.fill_rect(8.0 * u, 6.5 * u, 5.0 * u, 3.0 * u, p.glyph);
        }
        "forward" => {
            c.fill_polygon(
                &[(13.0 * u, 8.0 * u), (7.0 * u, 3.0 * u), (7.0 * u, 13.0 * u)],
                p.glyph,
            );
            c.fill_rect(3.0 * u, 6.5 * u, 5.0 * u, 3.0 * u, p.glyph);
        }
        "up" => {
            let lw = (0.7 * u).max(1.0);
            c.fill_rect(1.5 * u, 6.0 * u, 13.0 * u, 8.0 * u, p.folder);
            c.stroke_rect(1.5 * u, 6.0 * u, 13.0 * u, 8.0 * u, lw, p.folder_dark);
            c.fill_polygon(
                &[(8.0 * u, 1.0 * u), (12.0 * u, 5.5 * u), (4.0 * u, 5.5 * u)],
                p.green,
            );
            c.fill_rect(6.8 * u, 5.0 * u, 2.4 * u, 5.0 * u, p.green);
        }
        "tree" | "pane" => {
            let lw = u.max(1.0);
            c.fill_rect(1.5 * u, 2.5 * u, 13.0 * u, 11.0 * u, p.paper);
            c.stroke_rect(1.5 * u, 2.5 * u, 13.0 * u, 11.0 * u, lw, p.glyph);
            if name == "tree" {
                c.fill_rect(1.5 * u, 2.5 * u, 4.0 * u, 11.0 * u, p.blue);
                c.stroke_rect(1.5 * u, 2.5 * u, 4.0 * u, 11.0 * u, lw, p.glyph);
            } else {
                c.fill_rect(10.5 * u, 2.5 * u, 4.0 * u, 11.0 * u, p.blue);
                c.stroke_rect(10.5 * u, 2.5 * u, 4.0 * u, 11.0 * u, lw, p.glyph);
            }
        }
        "properties" => {
            let lw = (0.8 * u).max(1.0);
            c.fill_rect(3.5 * u, 1.5 * u, 9.0 * u, 13.0 * u, p.paper);
            c.stroke_rect(3.5 * u, 1.5 * u, 9.0 * u, 13.0 * u, lw, p.paper_line);
            for i in 0..4 {
                let yy = (4.5 + 2.5 * i as f32) * u;
                c.draw_line(5.5 * u, yy, 10.5 * u, yy, u.max(1.0), p.blue);
            }
        }
        "refresh" => {
            let lw = (1.6 * u).max(1.2);
            c.stroke_arc(8.0 * u, 8.0 * u, 5.0 * u, 30.0, 290.0, lw, p.green);
            c.fill_polygon(
                &[
                    (10.0 * u, 1.5 * u),
                    (14.5 * u, 5.0 * u),
                    (9.5 * u, 6.5 * u),
                ],
                p.green,
            );
        }
        "help" => {
            c.fill_circle(8.0 * u, 8.0 * u, 6.5 * u, p.blue);
            let white = (255, 255, 255);
            let lw = (1.4 * u).max(1.2);
            // Crisp "?" glyph inside the blue circle
            c.stroke_arc(8.0 * u, 6.0 * u, 2.1 * u, -20.0, 210.0, lw, white);
            c.draw_line(8.0 * u, 8.0 * u, 8.0 * u, 9.6 * u, lw, white);
            c.fill_circle(8.0 * u, 11.8 * u, (0.95 * u).max(0.9), white);
        }
        "start" => {
            c.fill_polygon(
                &[(4.0 * u, 2.5 * u), (13.0 * u, 8.0 * u), (4.0 * u, 13.5 * u)],
                p.green,
            );
        }
        "stop" => {
            c.fill_rect(3.5 * u, 3.5 * u, 9.0 * u, 9.0 * u, p.glyph);
        }
        "pause" => {
            c.fill_rect(3.5 * u, 3.0 * u, 3.2 * u, 10.0 * u, p.glyph);
            c.fill_rect(9.3 * u, 3.0 * u, 3.2 * u, 10.0 * u, p.glyph);
        }
        "resume" => {
            c.fill_rect(2.5 * u, 3.0 * u, 2.6 * u, 10.0 * u, p.glyph);
            c.fill_polygon(
                &[(7.0 * u, 3.0 * u), (14.0 * u, 8.0 * u), (7.0 * u, 13.0 * u)],
                p.green,
            );
        }
        "restart" => {
            c.fill_rect(2.5 * u, 3.0 * u, 3.0 * u, 10.0 * u, p.glyph);
            c.fill_polygon(
                &[(6.5 * u, 3.0 * u), (10.0 * u, 8.0 * u), (6.5 * u, 13.0 * u)],
                p.green,
            );
            c.fill_polygon(
                &[
                    (10.0 * u, 3.0 * u),
                    (13.5 * u, 8.0 * u),
                    (10.0 * u, 13.0 * u),
                ],
                p.green,
            );
        }
        "export" => {
            let lw = (0.8 * u).max(1.0);
            c.fill_rect(2.5 * u, 1.5 * u, 9.0 * u, 12.0 * u, p.paper);
            c.stroke_rect(2.5 * u, 1.5 * u, 9.0 * u, 12.0 * u, lw, p.paper_line);
            let alw = (1.6 * u).max(1.2);
            c.draw_line(8.0 * u, 12.0 * u, 14.0 * u, 12.0 * u, alw, p.green);
            c.draw_line(12.0 * u, 10.0 * u, 14.0 * u, 12.0 * u, alw, p.green);
            c.draw_line(12.0 * u, 14.0 * u, 14.0 * u, 12.0 * u, alw, p.green);
        }
        _ => {
            draw_folder(&mut c, u, p);
        }
    }

    IconPixmap {
        w: size,
        h: size,
        rgba: c.rgba,
    }
}
