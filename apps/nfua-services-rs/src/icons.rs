//! Crisp vector-rendered icons cached as RGBA buffers and alpha-blended onto `ShmSurface`.
//!
//! Renders at any HiDPI scale (100%–200%+) with 4x4 supersampled polygons and anti-aliased lines.

use std::collections::HashMap;
use std::f32::consts::PI;

use nfua_common_rs::shm_surface::ShmSurface;

use crate::palette::{Palette, ON_STATUS};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Glyph {
    Service,
    Shield,
    Start,
    Stop,
    Resume,
    Restart,
    Properties,
    Refresh,
    Help,
    Pane,
    Warning,
    Blocked,
    Search,
    Copy,
    More,
}

#[derive(Clone)]
struct CachedIcon {
    size: i32,
    rgba: Vec<u8>,
}

type IconKey = (Glyph, i32, bool, bool, (u8, u8, u8));

pub struct IconCache {
    map: HashMap<IconKey, CachedIcon>,
}

impl IconCache {
    pub fn new() -> Self {
        Self {
            map: HashMap::new(),
        }
    }

    pub fn clear(&mut self) {
        self.map.clear();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        surf: &mut ShmSurface,
        glyph: Glyph,
        x: i32,
        y: i32,
        size: i32,
        pal: &Palette,
        enabled: bool,
    ) {
        let sz = size.max(8);
        let key = (glyph, sz, pal.light, enabled, pal.accent);
        let icon = self
            .map
            .entry(key)
            .or_insert_with(|| render_icon(glyph, sz, pal, enabled));
        blit_rgba(surf, x, y, icon.size, &icon.rgba);
    }
}

fn blit_rgba(surf: &mut ShmSurface, dx: i32, dy: i32, size: i32, rgba: &[u8]) {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let pixels = surf.pixels_mut();
    for sy in 0..size {
        let py = dy + sy;
        if py < 0 || py >= sh {
            continue;
        }
        for sx in 0..size {
            let px = dx + sx;
            if px < 0 || px >= sw {
                continue;
            }
            let soff = ((sy * size + sx) * 4) as usize;
            let a = rgba[soff + 3] as u32;
            if a == 0 {
                continue;
            }
            let doff = ((py * sw + px) * 4) as usize;
            if a == 255 {
                pixels[doff] = rgba[soff + 2];
                pixels[doff + 1] = rgba[soff + 1];
                pixels[doff + 2] = rgba[soff];
                pixels[doff + 3] = 255;
            } else {
                let inv = 255 - a;
                pixels[doff] =
                    ((rgba[soff + 2] as u32 * a + pixels[doff] as u32 * inv + 127) / 255) as u8;
                pixels[doff + 1] =
                    ((rgba[soff + 1] as u32 * a + pixels[doff + 1] as u32 * inv + 127) / 255) as u8;
                pixels[doff + 2] =
                    ((rgba[soff] as u32 * a + pixels[doff + 2] as u32 * inv + 127) / 255) as u8;
                pixels[doff + 3] = 255;
            }
        }
    }
}

struct Canvas {
    size: i32,
    rgba: Vec<u8>,
}

impl Canvas {
    fn new(size: i32) -> Self {
        Self {
            size,
            rgba: vec![0u8; (size * size * 4) as usize],
        }
    }

    fn blend_px(&mut self, x: i32, y: i32, rgb: (u8, u8, u8), alpha: u8) {
        if x < 0 || y < 0 || x >= self.size || y >= self.size || alpha == 0 {
            return;
        }
        let off = ((y * self.size + x) * 4) as usize;
        let sa = alpha as f32 / 255.0;
        let da = self.rgba[off + 3] as f32 / 255.0;
        let out_a = sa + da * (1.0 - sa);
        if out_a <= 0.001 {
            return;
        }
        let blend = |sc: u8, dc: u8| -> u8 {
            let v = (sc as f32 * sa + dc as f32 * da * (1.0 - sa)) / out_a;
            v.round().clamp(0.0, 255.0) as u8
        };
        self.rgba[off] = blend(rgb.0, self.rgba[off]);
        self.rgba[off + 1] = blend(rgb.1, self.rgba[off + 1]);
        self.rgba[off + 2] = blend(rgb.2, self.rgba[off + 2]);
        self.rgba[off + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    }

    fn fill_rect_f(&mut self, x: f32, y: f32, w: f32, h: f32, rgb: (u8, u8, u8)) {
        let x0 = x.floor().max(0.0) as i32;
        let y0 = y.floor().max(0.0) as i32;
        let x1 = (x + w).ceil().min(self.size as f32) as i32;
        let y1 = (y + h).ceil().min(self.size as f32) as i32;
        for py in y0..y1 {
            let cy0 = (py as f32).max(y);
            let cy1 = ((py + 1) as f32).min(y + h);
            let fy = (cy1 - cy0).max(0.0);
            if fy <= 0.0 {
                continue;
            }
            for px in x0..x1 {
                let cx0 = (px as f32).max(x);
                let cx1 = ((px + 1) as f32).min(x + w);
                let fx = (cx1 - cx0).max(0.0);
                let cov = fx * fy;
                if cov > 0.01 {
                    self.blend_px(px, py, rgb, (cov * 255.0).round() as u8);
                }
            }
        }
    }

    fn stroke_rect_f(&mut self, x: f32, y: f32, w: f32, h: f32, lw: f32, rgb: (u8, u8, u8)) {
        self.fill_rect_f(x, y, w, lw, rgb);
        self.fill_rect_f(x, y + h - lw, w, lw, rgb);
        self.fill_rect_f(x, y, lw, h, rgb);
        self.fill_rect_f(x + w - lw, y, lw, h, rgb);
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, rgb: (u8, u8, u8)) {
        let x0 = (cx - r - 1.0).floor().max(0.0) as i32;
        let y0 = (cy - r - 1.0).floor().max(0.0) as i32;
        let x1 = (cx + r + 1.0).ceil().min(self.size as f32) as i32;
        let y1 = (cy + r + 1.0).ceil().min(self.size as f32) as i32;
        for py in y0..y1 {
            for px in x0..x1 {
                let d = ((px as f32 + 0.5 - cx).powi(2) + (py as f32 + 0.5 - cy).powi(2)).sqrt();
                let cov = (r + 0.5 - d).clamp(0.0, 1.0);
                if cov > 0.01 {
                    self.blend_px(px, py, rgb, (cov * 255.0).round() as u8);
                }
            }
        }
    }

    fn stroke_circle(&mut self, cx: f32, cy: f32, r: f32, lw: f32, rgb: (u8, u8, u8)) {
        let hr = lw * 0.5;
        let x0 = (cx - r - hr - 1.0).floor().max(0.0) as i32;
        let y0 = (cy - r - hr - 1.0).floor().max(0.0) as i32;
        let x1 = (cx + r + hr + 1.0).ceil().min(self.size as f32) as i32;
        let y1 = (cy + r + hr + 1.0).ceil().min(self.size as f32) as i32;
        for py in y0..y1 {
            for px in x0..x1 {
                let d = ((px as f32 + 0.5 - cx).powi(2) + (py as f32 + 0.5 - cy).powi(2)).sqrt();
                let ring_d = (d - r).abs();
                let cov = (hr + 0.5 - ring_d).clamp(0.0, 1.0);
                if cov > 0.01 {
                    self.blend_px(px, py, rgb, (cov * 255.0).round() as u8);
                }
            }
        }
    }

    fn draw_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, lw: f32, rgb: (u8, u8, u8)) {
        let hr = lw * 0.5;
        let min_x = (x0.min(x1) - hr - 1.5).floor().max(0.0) as i32;
        let max_x = (x0.max(x1) + hr + 1.5).ceil().min(self.size as f32) as i32;
        let min_y = (y0.min(y1) - hr - 1.5).floor().max(0.0) as i32;
        let max_y = (y0.max(y1) + hr + 1.5).ceil().min(self.size as f32) as i32;
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len2 = dx * dx + dy * dy;
        for py in min_y..max_y {
            for px in min_x..max_x {
                let fx = px as f32 + 0.5;
                let fy = py as f32 + 0.5;
                let t = if len2 > 1e-6 {
                    (((fx - x0) * dx + (fy - y0) * dy) / len2).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let cx = x0 + t * dx;
                let cy = y0 + t * dy;
                let d = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();
                let cov = (hr + 0.5 - d).clamp(0.0, 1.0);
                if cov > 0.01 {
                    self.blend_px(px, py, rgb, (cov * 255.0).round() as u8);
                }
            }
        }
    }

    fn fill_poly(&mut self, pts: &[(f32, f32)], rgb: (u8, u8, u8)) {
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
        let x0 = (min_x - 1.0).floor().max(0.0) as i32;
        let y0 = (min_y - 1.0).floor().max(0.0) as i32;
        let x1 = (max_x + 1.0).ceil().min(self.size as f32) as i32;
        let y1 = (max_y + 1.0).ceil().min(self.size as f32) as i32;
        for py in y0..y1 {
            for px in x0..x1 {
                let mut hits = 0u32;
                for sy in 0..4 {
                    let fy = py as f32 + (sy as f32 + 0.5) * 0.25;
                    for sx in 0..4 {
                        let fx = px as f32 + (sx as f32 + 0.5) * 0.25;
                        if point_in_poly(fx, fy, pts) {
                            hits += 1;
                        }
                    }
                }
                if hits > 0 {
                    let a = ((hits * 255 + 8) / 16).min(255) as u8;
                    self.blend_px(px, py, rgb, a);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_gear(
        &mut self,
        cx: f32,
        cy: f32,
        r_out: f32,
        fill: (u8, u8, u8),
        edge: (u8, u8, u8),
        teeth: usize,
        turn: f32,
        lw: f32,
    ) {
        let r_in = r_out * 0.78;
        let r_hole = r_out * 0.36;
        let n = teeth * 4;
        let mut pts = Vec::with_capacity(n);
        for k in 0..n {
            let a = turn + 2.0 * PI * (k as f32) / (n as f32);
            let r = if k % 4 == 1 || k % 4 == 2 { r_out } else { r_in };
            pts.push((cx + a.cos() * r, cy + a.sin() * r));
        }
        let x0 = (cx - r_out - 2.0).floor().max(0.0) as i32;
        let y0 = (cy - r_out - 2.0).floor().max(0.0) as i32;
        let x1 = (cx + r_out + 2.0).ceil().min(self.size as f32) as i32;
        let y1 = (cy + r_out + 2.0).ceil().min(self.size as f32) as i32;

        for py in y0..y1 {
            for px in x0..x1 {
                let mut fill_hits = 0u32;
                let mut edge_hits = 0u32;
                for sy in 0..4 {
                    let fy = py as f32 + (sy as f32 + 0.5) * 0.25;
                    for sx in 0..4 {
                        let fx = px as f32 + (sx as f32 + 0.5) * 0.25;
                        let dist_c = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();
                        if dist_c < r_hole {
                            continue;
                        }
                        if point_in_poly(fx, fy, &pts) {
                            let near_hole = (dist_c - r_hole) < lw * 0.9;
                            let near_outer = poly_edge_dist(fx, fy, &pts) < lw * 0.9;
                            if near_hole || near_outer {
                                edge_hits += 1;
                            } else {
                                fill_hits += 1;
                            }
                        }
                    }
                }
                let tot = fill_hits + edge_hits;
                if tot > 0 {
                    let a = ((tot * 255 + 8) / 16).min(255) as u8;
                    let ef = edge_hits as f32 / tot as f32;
                    let col = (
                        (fill.0 as f32 * (1.0 - ef) + edge.0 as f32 * ef).round() as u8,
                        (fill.1 as f32 * (1.0 - ef) + edge.1 as f32 * ef).round() as u8,
                        (fill.2 as f32 * (1.0 - ef) + edge.2 as f32 * ef).round() as u8,
                    );
                    self.blend_px(px, py, col, a);
                }
            }
        }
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

fn poly_edge_dist(x: f32, y: f32, pts: &[(f32, f32)]) -> f32 {
    let mut best = f32::MAX;
    let n = pts.len();
    for i in 0..n {
        let (x0, y0) = pts[i];
        let (x1, y1) = pts[(i + 1) % n];
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len2 = dx * dx + dy * dy;
        let t = if len2 > 1e-6 {
            (((x - x0) * dx + (y - y0) * dy) / len2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let cx = x0 + t * dx;
        let cy = y0 + t * dy;
        let d = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
        if d < best {
            best = d;
        }
    }
    best
}

fn render_icon(glyph: Glyph, size: i32, pal: &Palette, enabled: bool) -> CachedIcon {
    let mut c = Canvas::new(size);
    let u = size as f32 / 16.0;
    let fg = if enabled { pal.glyph } else { pal.glyph_dim };
    let accent = if enabled { pal.accent } else { pal.glyph_dim };
    let crimson = if enabled { pal.crimson } else { pal.glyph_dim };
    let on_solid = if enabled { ON_STATUS } else { pal.glyph_dim };
    let paper = pal.paper;
    let paper_line = if enabled { pal.paper_line } else { pal.glyph_dim };

    match glyph {
        Glyph::Service => {
            c.draw_gear(
                8.0 * u,
                8.0 * u,
                6.8 * u,
                pal.gear,
                pal.gear_dark,
                8,
                0.1,
                (0.8 * u).max(1.0),
            );
        }
        Glyph::Shield => {
            let pts = [
                (8.0 * u, 1.6 * u),
                (13.8 * u, 3.6 * u),
                (13.4 * u, 8.6 * u),
                (11.2 * u, 12.2 * u),
                (8.0 * u, 14.4 * u),
                (4.8 * u, 12.2 * u),
                (2.6 * u, 8.6 * u),
                (2.2 * u, 3.6 * u),
            ];
            c.fill_poly(&pts, pal.amber);
            let lw = (0.8 * u).max(1.0);
            for i in 0..pts.len() {
                let (x0, y0) = pts[i];
                let (x1, y1) = pts[(i + 1) % pts.len()];
                c.draw_line(x0, y0, x1, y1, lw, pal.gear_dark);
            }
            c.fill_rect_f(7.2 * u, 4.8 * u, 1.6 * u, 4.4 * u, (0x18, 0x1a, 0x1f));
            c.fill_rect_f(7.2 * u, 10.3 * u, 1.6 * u, 1.6 * u, (0x18, 0x1a, 0x1f));
        }
        Glyph::Start => {
            c.fill_poly(
                &[(4.2 * u, 2.8 * u), (13.0 * u, 8.0 * u), (4.2 * u, 13.2 * u)],
                on_solid,
            );
        }
        Glyph::Stop => {
            c.fill_rect_f(3.8 * u, 3.8 * u, 8.4 * u, 8.4 * u, crimson);
        }
        Glyph::Resume => {
            c.fill_rect_f(3.0 * u, 3.2 * u, 2.4 * u, 9.6 * u, on_solid);
            c.fill_poly(
                &[(7.0 * u, 3.2 * u), (13.6 * u, 8.0 * u), (7.0 * u, 12.8 * u)],
                on_solid,
            );
        }
        Glyph::Restart => {
            let cx = 8.0 * u;
            let cy = 8.0 * u;
            let r = 4.8 * u;
            let lw = (1.6 * u).max(1.2);
            let steps = 26;
            for i in 0..steps {
                let a0 = (-25.0 + 275.0 * i as f32 / steps as f32).to_radians();
                let a1 = (-25.0 + 275.0 * (i + 1) as f32 / steps as f32).to_radians();
                c.draw_line(
                    cx + a0.cos() * r,
                    cy - a0.sin() * r,
                    cx + a1.cos() * r,
                    cy - a1.sin() * r,
                    lw,
                    accent,
                );
            }
            c.fill_poly(
                &[(9.8 * u, 1.6 * u), (14.4 * u, 5.0 * u), (9.4 * u, 6.4 * u)],
                accent,
            );
        }
        Glyph::Properties => {
            let lw = (1.3 * u).max(1.1);
            c.draw_line(2.6 * u, 4.5 * u, 13.4 * u, 4.5 * u, lw, fg);
            c.draw_line(2.6 * u, 8.0 * u, 13.4 * u, 8.0 * u, lw, fg);
            c.draw_line(2.6 * u, 11.5 * u, 13.4 * u, 11.5 * u, lw, fg);
            c.fill_circle(5.5 * u, 4.5 * u, 1.8 * u, accent);
            c.fill_circle(10.5 * u, 8.0 * u, 1.8 * u, accent);
            c.fill_circle(6.5 * u, 11.5 * u, 1.8 * u, accent);
        }
        Glyph::Refresh => {
            let cx = 8.0 * u;
            let cy = 8.0 * u;
            let r = 4.8 * u;
            let lw = (1.6 * u).max(1.2);
            let steps = 26;
            for i in 0..steps {
                let a0 = (-25.0 + 275.0 * i as f32 / steps as f32).to_radians();
                let a1 = (-25.0 + 275.0 * (i + 1) as f32 / steps as f32).to_radians();
                c.draw_line(
                    cx + a0.cos() * r,
                    cy - a0.sin() * r,
                    cx + a1.cos() * r,
                    cy - a1.sin() * r,
                    lw,
                    fg,
                );
            }
            c.fill_poly(
                &[(9.8 * u, 1.6 * u), (14.4 * u, 5.0 * u), (9.4 * u, 6.4 * u)],
                fg,
            );
        }
        Glyph::Help => {
            c.fill_circle(8.0 * u, 8.0 * u, 6.6 * u, accent);
            let w = if enabled { pal.on_accent } else { pal.glyph_dim };
            let lw = (1.4 * u).max(1.2);
            c.draw_line(6.2 * u, 5.6 * u, 7.2 * u, 4.4 * u, lw, w);
            c.draw_line(7.2 * u, 4.4 * u, 9.0 * u, 4.4 * u, lw, w);
            c.draw_line(9.0 * u, 4.4 * u, 9.9 * u, 5.6 * u, lw, w);
            c.draw_line(9.9 * u, 5.6 * u, 9.6 * u, 6.9 * u, lw, w);
            c.draw_line(9.6 * u, 6.9 * u, 8.0 * u, 8.1 * u, lw, w);
            c.draw_line(8.0 * u, 8.1 * u, 8.0 * u, 9.4 * u, lw, w);
            c.fill_circle(8.0 * u, 11.4 * u, 0.9 * u, w);
        }
        Glyph::Pane => {
            c.fill_rect_f(1.8 * u, 2.8 * u, 12.4 * u, 10.4 * u, paper);
            c.fill_rect_f(10.0 * u, 2.8 * u, 4.2 * u, 10.4 * u, accent);
            c.stroke_rect_f(1.8 * u, 2.8 * u, 12.4 * u, 10.4 * u, (1.1 * u).max(1.0), fg);
        }
        Glyph::Warning => {
            let pts = [(8.0 * u, 1.4 * u), (15.0 * u, 14.0 * u), (1.0 * u, 14.0 * u)];
            c.fill_poly(&pts, (0xf5, 0x9e, 0x0b));
            let lw = (0.7 * u).max(1.0);
            for i in 0..3 {
                let (x0, y0) = pts[i];
                let (x1, y1) = pts[(i + 1) % 3];
                c.draw_line(x0, y0, x1, y1, lw, (0x92, 0x40, 0x0e));
            }
            c.fill_rect_f(7.2 * u, 5.2 * u, 1.6 * u, 4.8 * u, (0x18, 0x1a, 0x1f));
            c.fill_rect_f(7.2 * u, 11.2 * u, 1.6 * u, 1.6 * u, (0x18, 0x1a, 0x1f));
        }
        Glyph::Blocked => {
            c.fill_circle(8.0 * u, 8.0 * u, 6.8 * u, (0xdc, 0x26, 0x26));
            let lw = (1.8 * u).max(1.4);
            c.draw_line(5.0 * u, 5.0 * u, 11.0 * u, 11.0 * u, lw, (255, 255, 255));
            c.draw_line(11.0 * u, 5.0 * u, 5.0 * u, 11.0 * u, lw, (255, 255, 255));
        }
        Glyph::Search => {
            let col = pal.text_muted;
            let lw = (1.5 * u).max(1.2);
            c.stroke_circle(6.8 * u, 6.8 * u, 4.1 * u, lw, col);
            c.draw_line(9.9 * u, 9.9 * u, 13.6 * u, 13.6 * u, lw * 1.1, col);
        }
        Glyph::Copy => {
            let lw = (1.1 * u).max(1.0);
            c.stroke_rect_f(5.5 * u, 2.2 * u, 7.6 * u, 9.2 * u, lw, paper_line);
            c.fill_rect_f(3.0 * u, 4.8 * u, 7.6 * u, 9.2 * u, paper);
            c.stroke_rect_f(3.0 * u, 4.8 * u, 7.6 * u, 9.2 * u, lw, fg);
        }
        Glyph::More => {
            c.fill_circle(3.8 * u, 8.0 * u, 1.3 * u, fg);
            c.fill_circle(8.0 * u, 8.0 * u, 1.3 * u, fg);
            c.fill_circle(12.2 * u, 8.0 * u, 1.3 * u, fg);
        }
    }

    if !enabled && matches!(glyph, Glyph::Service | Glyph::Shield) {
        for px in c.rgba.as_chunks_mut::<4>().0 {
            px[3] = ((px[3] as u32 * 110) / 255) as u8;
        }
    }

    CachedIcon {
        size,
        rgba: c.rgba,
    }
}
