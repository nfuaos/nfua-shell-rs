//! Crisp anti-aliased vector icons matching `nfua-firewall/icons.py` 1:1 on a 16x16 unit grid,
//! plus real PNG/SVG slot loading via `IconLoader` for `app` (`firewall.app`) and `shield_uac`
//! (`symbol.admin-shield`). Every NFUA 3x3 emblem uses strict 90-degree sharp corners (`rx=0`).

use std::collections::HashMap;
use std::f32::consts::PI;

use nfua_common_rs::icon_loader::{IconLoader, IconPixmap};

use crate::theme::{darken, Palette, Rgb};
use crate::ui_draw::{
    draw_toggle_modern_clipped, fill_rounded_rect_clipped, stroke_rounded_rect_clipped,
    surface_rect, PixelTarget, UiRect,
};

#[derive(Default)]
pub struct FirewallIcons {
    loader: IconLoader,
    cache: HashMap<(String, u32, bool), IconPixmap>,
}

impl FirewallIcons {
    pub fn new() -> Self {
        Self {
            loader: IconLoader::new(),
            cache: HashMap::new(),
        }
    }

    pub fn icon_loader_mut(&mut self) -> &mut IconLoader {
        &mut self.loader
    }

    pub fn clear(&mut self) {
        self.cache.clear();
    }

    pub fn get(&mut self, name: &str, size: u32, pal: &Palette) -> &IconPixmap {
        let sz = size.clamp(12, 256);
        let key = (name.to_string(), sz, pal.is_light);
        if !self.cache.contains_key(&key) {
            let pix = self.build_icon(name, sz, pal);
            self.cache.insert(key.clone(), pix);
        }
        self.cache.get(&key).expect("icon inserted")
    }

    #[allow(clippy::too_many_arguments)]
    pub fn blit_clipped<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        x: i32,
        y: i32,
        clip: UiRect,
        name: &str,
        size: u32,
        pal: &Palette,
    ) {
        let sz = size.clamp(12, 256);
        let key = (name.to_string(), sz, pal.is_light);
        if !self.cache.contains_key(&key) {
            let pix = self.build_icon(name, sz, pal);
            self.cache.insert(key.clone(), pix);
        }
        if let Some(pix) = self.cache.get(&key) {
            blit_pixmap_clipped(surf, x, y, clip, pix);
        }
    }

    fn build_icon(&mut self, name: &str, size: u32, pal: &Palette) -> IconPixmap {
        if name == "app" {
            if let Some(ic) = self
                .loader
                .load_any(&["firewall.app", "nfua-firewall"], size)
            {
                return ic;
            }
            return render_app_fallback(size, pal);
        }
        if name == "shield_uac" {
            if let Some(ic) = self.loader.load_any(&["symbol.admin-shield"], size) {
                return ic;
            }
            return render_admin_shield(size, pal);
        }
        render_vector(name, size, pal)
    }

    /// Build `_NET_WM_ICON` ARGB32 cardinal array (`[w, h, pixels..., w2, h2, ...]`).
    pub fn net_wm_icon(&mut self, pal: &Palette) -> Vec<u32> {
        let mut out = Vec::new();
        for &sz in &[32u32, 48u32] {
            let ic = self.get("app", sz, pal).clone();
            out.push(ic.w);
            out.push(ic.h);
            for px in ic.rgba.as_chunks::<4>().0 {
                let a = px[3] as u32;
                let r = px[0] as u32;
                let g = px[1] as u32;
                let b = px[2] as u32;
                out.push((a << 24) | (r << 16) | (g << 8) | b);
            }
        }
        out
    }
}

/// Straight-alpha RGBA8 drawing canvas on a 16x16 virtual coordinate grid.
struct Canvas {
    size: u32,
    u: f32,
    rgba: Vec<u8>,
}

impl Canvas {
    fn new(size: u32) -> Self {
        Self {
            size,
            u: size as f32 / 16.0,
            rgba: vec![0u8; (size as usize) * (size as usize) * 4],
        }
    }

    fn into_pixmap(self) -> IconPixmap {
        IconPixmap {
            w: self.size,
            h: self.size,
            rgba: self.rgba,
        }
    }

    #[inline]
    fn blend_px(&mut self, px: i32, py: i32, rgb: Rgb, cov: f32) {
        if px < 0 || py < 0 || px >= self.size as i32 || py >= self.size as i32 || cov <= 0.002 {
            return;
        }
        let sa = cov.clamp(0.0, 1.0);
        let off = ((py as usize) * (self.size as usize) + (px as usize)) * 4;
        let da = self.rgba[off + 3] as f32 / 255.0;
        let out_a = sa + da * (1.0 - sa);
        if out_a <= 1e-5 {
            return;
        }
        let blend_c = |sc: u8, dc: u8| -> u8 {
            let v = (sc as f32 * sa + dc as f32 * da * (1.0 - sa)) / out_a;
            v.round().clamp(0.0, 255.0) as u8
        };
        self.rgba[off] = blend_c(rgb.0, self.rgba[off]);
        self.rgba[off + 1] = blend_c(rgb.1, self.rgba[off + 1]);
        self.rgba[off + 2] = blend_c(rgb.2, self.rgba[off + 2]);
        self.rgba[off + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    }

    fn draw_sdf<F: Fn(f32, f32) -> f32>(&mut self, min_u: (f32, f32), max_u: (f32, f32), rgb: Rgb, alpha: f32, sdf: F) {
        let px0 = ((min_u.0 * self.u).floor() as i32 - 2).max(0);
        let py0 = ((min_u.1 * self.u).floor() as i32 - 2).max(0);
        let px1 = ((max_u.0 * self.u).ceil() as i32 + 2).min(self.size as i32 - 1);
        let py1 = ((max_u.1 * self.u).ceil() as i32 + 2).min(self.size as i32 - 1);
        let inv_u = 1.0 / self.u;
        for py in py0..=py1 {
            let uy = (py as f32 + 0.5) * inv_u;
            for px in px0..=px1 {
                let ux = (px as f32 + 0.5) * inv_u;
                let d_px = sdf(ux, uy) * self.u;
                if d_px < 0.75 {
                    let cov = (0.5 - d_px).clamp(0.0, 1.0) * alpha;
                    self.blend_px(px, py, rgb, cov);
                }
            }
        }
    }

    fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, rgb: Rgb) {
        let cx = x + w * 0.5;
        let cy = y + h * 0.5;
        let hx = w * 0.5;
        let hy = h * 0.5;
        self.draw_sdf((x, y), (x + w, y + h), rgb, 1.0, |px, py| {
            let dx = (px - cx).abs() - hx;
            let dy = (py - cy).abs() - hy;
            dx.max(dy).min(0.0) + (dx.max(0.0).hypot(dy.max(0.0)))
        });
    }

    fn fill_rect_sharp(&mut self, x0: i32, y0: i32, w: i32, h: i32, rgb: Rgb) {
        let x1 = (x0 + w).min(self.size as i32);
        let y1 = (y0 + h).min(self.size as i32);
        for py in y0.max(0)..y1 {
            for px in x0.max(0)..x1 {
                self.blend_px(px, py, rgb, 1.0);
            }
        }
    }

    fn stroke_rect(&mut self, x: f32, y: f32, w: f32, h: f32, stroke_u: f32, rgb: Rgb) {
        let cx = x + w * 0.5;
        let cy = y + h * 0.5;
        let hx = w * 0.5;
        let hy = h * 0.5;
        let half = stroke_u * 0.5;
        self.draw_sdf(
            (x - stroke_u, y - stroke_u),
            (x + w + stroke_u, y + h + stroke_u),
            rgb,
            1.0,
            |px, py| {
                let dx = (px - cx).abs() - hx;
                let dy = (py - cy).abs() - hy;
                let d = dx.max(dy).min(0.0) + (dx.max(0.0).hypot(dy.max(0.0)));
                d.abs() - half
            },
        );
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, rgb: Rgb) {
        self.draw_sdf((cx - r, cy - r), (cx + r, cy + r), rgb, 1.0, |px, py| {
            (px - cx).hypot(py - cy) - r
        });
    }

    fn stroke_circle(&mut self, cx: f32, cy: f32, r: f32, stroke_u: f32, rgb: Rgb, alpha: f32) {
        let half = stroke_u * 0.5;
        self.draw_sdf(
            (cx - r - stroke_u, cy - r - stroke_u),
            (cx + r + stroke_u, cy + r + stroke_u),
            rgb,
            alpha,
            |px, py| ((px - cx).hypot(py - cy) - r).abs() - half,
        );
    }

    fn stroke_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, width_u: f32, rgb: Rgb) {
        let half = width_u * 0.5;
        let min_x = x0.min(x1) - width_u;
        let min_y = y0.min(y1) - width_u;
        let max_x = x0.max(x1) + width_u;
        let max_y = y0.max(y1) + width_u;
        self.draw_sdf((min_x, min_y), (max_x, max_y), rgb, 1.0, |px, py| {
            dist_seg(px, py, x0, y0, x1, y1) - half
        });
    }

    fn fill_polygon(&mut self, pts: &[(f32, f32)], rgb: Rgb) {
        if pts.len() < 3 {
            return;
        }
        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_y = f32::MIN;
        for &(x, y) in pts {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        self.draw_sdf((min_x, min_y), (max_x, max_y), rgb, 1.0, |px, py| {
            sdf_polygon(px, py, pts)
        });
    }

    fn stroke_polygon(&mut self, pts: &[(f32, f32)], width_u: f32, rgb: Rgb) {
        if pts.len() < 2 {
            return;
        }
        let half = width_u * 0.5;
        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_y = f32::MIN;
        for &(x, y) in pts {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        self.draw_sdf(
            (min_x - width_u, min_y - width_u),
            (max_x + width_u, max_y + width_u),
            rgb,
            1.0,
            |px, py| sdf_polygon(px, py, pts).abs() - half,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_arc(
        &mut self,
        cx: f32,
        cy: f32,
        r: f32,
        start_deg: f32,
        span_deg: f32,
        width_u: f32,
        rgb: Rgb,
    ) {
        let steps = 28;
        let s_rad = start_deg * PI / 180.0;
        let sp_rad = span_deg * PI / 180.0;
        let mut prev = (cx + r * s_rad.cos(), cy - r * s_rad.sin());
        for i in 1..=steps {
            let a = s_rad + sp_rad * (i as f32 / steps as f32);
            let cur = (cx + r * a.cos(), cy - r * a.sin());
            self.stroke_line(prev.0, prev.1, cur.0, cur.1, width_u, rgb);
            prev = cur;
        }
    }
}

fn dist_seg(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32) -> f32 {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len2 = dx * dx + dy * dy;
    if len2 <= 1e-6 {
        return (px - x0).hypot(py - y0);
    }
    let t = (((px - x0) * dx + (py - y0) * dy) / len2).clamp(0.0, 1.0);
    (px - (x0 + t * dx)).hypot(py - (y0 + t * dy))
}

fn sdf_polygon(px: f32, py: f32, pts: &[(f32, f32)]) -> f32 {
    let mut min_d = f32::MAX;
    let mut inside = false;
    let n = pts.len();
    for i in 0..n {
        let (x0, y0) = pts[i];
        let (x1, y1) = pts[(i + 1) % n];
        min_d = min_d.min(dist_seg(px, py, x0, y0, x1, y1));
        let cond = (y0 > py) != (y1 > py);
        if cond {
            let ix = x0 + (py - y0) * (x1 - x0) / (y1 - y0);
            if px < ix {
                inside = !inside;
            }
        }
    }
    if inside {
        -min_d
    } else {
        min_d
    }
}

fn shield_polygon(x: f32, y: f32, w: f32, h: f32) -> Vec<(f32, f32)> {
    vec![
        (x + w * 0.5, y),
        (x + w, y + h * 0.14),
        (x + w * 0.98, y + h * 0.48),
        (x + w * 0.85, y + h * 0.76),
        (x + w * 0.5, y + h),
        (x + w * 0.15, y + h * 0.76),
        (x + w * 0.02, y + h * 0.48),
        (x, y + h * 0.14),
    ]
}

fn draw_wall(cv: &mut Canvas, x: f32, y: f32, w: f32, h: f32, pal: &Palette, rows: usize) {
    cv.fill_rect(x, y, w, h, pal.brick_line);
    let rh = h / rows as f32;
    let gap = (rh * 0.18).max(0.35);
    let bw = w * 0.5;
    for r in 0..rows {
        let off = if r % 2 == 0 { 0.0 } else { -bw * 0.5 };
        let mut bx = x + off;
        while bx < x + w {
            let x0 = bx.max(x) + gap * 0.5;
            let x1 = (bx + bw).min(x + w) - gap * 0.5;
            if x1 > x0 {
                cv.fill_rect(x0, y + r as f32 * rh + gap * 0.5, x1 - x0, rh - gap, pal.brick);
            }
            bx += bw;
        }
    }
}

/// Strict 90-degree sharp NFUA 3x3 emblem inside an admin shield (fallback when user asset slot is absent).
fn render_admin_shield(size: u32, pal: &Palette) -> IconPixmap {
    let mut cv = Canvas::new(size);
    let poly = shield_polygon(1.8, 1.0, 12.4, 14.0);
    cv.fill_polygon(&poly, (0x16, 0x3b, 0x6b));
    cv.stroke_polygon(&poly, 0.9, pal.shield_blue);
    // Strict 90-degree 3x3 grid inside shield (Rule #1: zero rounded corners!)
    let grid_px = ((size as f32) * 0.52).round() as i32;
    let cell = (grid_px / 4).max(1);
    let gap = (cell / 3).max(1);
    let total = cell * 3 + gap * 2;
    let x0 = (size as i32 - total) / 2;
    let y0 = ((size as f32) * 0.25).round() as i32;
    let cyan: Rgb = (0x38, 0xbd, 0xf8);
    let gold: Rgb = (0xff, 0xd7, 0x00);
    for r in 0..3 {
        for c in 0..3 {
            let col = if r == 1 && c == 1 { gold } else { cyan };
            cv.fill_rect_sharp(x0 + c * (cell + gap), y0 + r * (cell + gap), cell, cell, col);
        }
    }
    cv.into_pixmap()
}

fn render_app_fallback(size: u32, pal: &Palette) -> IconPixmap {
    let mut cv = Canvas::new(size);
    draw_wall(&mut cv, 1.5, 2.5, 11.5, 10.5, pal, 4);
    let poly = shield_polygon(7.2, 6.2, 7.6, 8.8);
    cv.fill_polygon(&poly, pal.green);
    cv.stroke_polygon(&poly, 0.7, darken(pal.green, 0.72));
    cv.stroke_line(9.3, 10.5, 10.6, 12.0, 1.2, (255, 255, 255));
    cv.stroke_line(10.6, 12.0, 12.9, 9.0, 1.2, (255, 255, 255));
    cv.into_pixmap()
}

fn draw_shield_state(cv: &mut Canvas, kind: &str, pal: &Palette) {
    let poly = shield_polygon(2.0, 1.0, 12.0, 14.0);
    let fill = match kind {
        "on" => pal.green,
        "off" => pal.red,
        _ => pal.yellow,
    };
    cv.fill_polygon(&poly, fill);
    cv.stroke_polygon(&poly, 0.75, darken(fill, 0.72));
    let white = (255, 255, 255);
    match kind {
        "on" => {
            cv.stroke_line(5.0, 8.0, 7.3, 10.5, 1.7, white);
            cv.stroke_line(7.3, 10.5, 11.0, 5.5, 1.7, white);
        }
        "off" => {
            cv.stroke_line(5.5, 5.0, 10.5, 10.5, 1.7, white);
            cv.stroke_line(10.5, 5.0, 5.5, 10.5, 1.7, white);
        }
        _ => {
            cv.stroke_line(8.0, 4.5, 8.0, 8.8, 1.7, white);
            cv.fill_circle(8.0, 11.2, 0.9, white);
        }
    }
}

fn draw_rule_badge(cv: &mut Canvas, allow: bool, on: bool, pal: &Palette) {
    let col = if on {
        if allow { pal.green } else { pal.red }
    } else {
        pal.glyph_dim
    };
    cv.fill_circle(8.0, 8.0, 6.5, col);
    let white = (255, 255, 255);
    if allow {
        cv.stroke_line(4.8, 8.2, 7.2, 10.6, 1.8, white);
        cv.stroke_line(7.2, 10.6, 11.3, 5.6, 1.8, white);
    } else {
        cv.stroke_line(4.5, 8.0, 11.5, 8.0, 1.8, white);
    }
}

fn render_vector(name: &str, size: u32, pal: &Palette) -> IconPixmap {
    let mut cv = Canvas::new(size);
    let lw = 1.1;
    match name {
        "shield_on" => draw_shield_state(&mut cv, "on", pal),
        "shield_off" => draw_shield_state(&mut cv, "off", pal),
        "shield_warn" => draw_shield_state(&mut cv, "warn", pal),
        "shield_amber" => {
            let poly = shield_polygon(2.0, 1.0, 12.0, 14.0);
            cv.fill_polygon(&poly, pal.yellow);
            cv.stroke_polygon(&poly, 0.75, darken(pal.yellow, 0.72));
            let white = (255, 255, 255);
            cv.stroke_line(5.2, 8.0, 10.8, 8.0, 1.9, white);
        }
        "search" => {
            cv.stroke_circle(6.8, 6.8, 4.4, 1.5, pal.text_dim, 1.0);
            cv.stroke_line(10.1, 10.1, 13.8, 13.8, 1.8, pal.text_dim);
        }
        "activity" => {
            cv.stroke_line(1.5, 8.5, 4.5, 8.5, 1.5, pal.blue);
            cv.stroke_line(4.5, 8.5, 6.5, 3.5, 1.5, pal.blue);
            cv.stroke_line(6.5, 3.5, 9.5, 12.5, 1.5, pal.blue);
            cv.stroke_line(9.5, 12.5, 11.5, 8.5, 1.5, pal.blue);
            cv.stroke_line(11.5, 8.5, 14.5, 8.5, 1.5, pal.blue);
        }
        "plus" => {
            cv.stroke_line(8.0, 3.2, 8.0, 12.8, 1.9, pal.tok.accent_ink);
            cv.stroke_line(3.2, 8.0, 12.8, 8.0, 1.9, pal.tok.accent_ink);
        }
        "allow" | "enable" => draw_rule_badge(&mut cv, true, true, pal),
        "allow_off" | "disable" => draw_rule_badge(&mut cv, true, false, pal),
        "block" => draw_rule_badge(&mut cv, false, true, pal),
        "block_off" => draw_rule_badge(&mut cv, false, false, pal),
        "inbound" => {
            draw_wall(&mut cv, 8.5, 2.0, 6.0, 12.0, pal, 4);
            cv.stroke_line(1.0, 8.0, 7.0, 8.0, 1.7, pal.blue);
            cv.stroke_line(4.5, 5.5, 7.0, 8.0, 1.7, pal.blue);
            cv.stroke_line(7.0, 8.0, 4.5, 10.5, 1.7, pal.blue);
        }
        "outbound" => {
            draw_wall(&mut cv, 1.5, 2.0, 6.0, 12.0, pal, 4);
            cv.stroke_line(9.0, 8.0, 15.0, 8.0, 1.7, pal.blue);
            cv.stroke_line(12.5, 5.5, 15.0, 8.0, 1.7, pal.blue);
            cv.stroke_line(15.0, 8.0, 12.5, 10.5, 1.7, pal.blue);
        }
        "wall" => {
            draw_wall(&mut cv, 1.5, 3.0, 13.0, 10.0, pal, 4);
        }
        "monitor" => {
            cv.fill_rect(1.5, 2.5, 13.0, 9.0, pal.blue);
            cv.stroke_rect(1.5, 2.5, 13.0, 9.0, lw, pal.glyph);
            cv.stroke_line(8.0, 11.5, 8.0, 13.5, lw, pal.glyph);
            cv.stroke_line(5.0, 13.5, 11.0, 13.5, lw, pal.glyph);
            cv.stroke_line(3.0, 9.0, 6.0, 6.0, lw, (255, 255, 255));
            cv.stroke_line(6.0, 6.0, 8.5, 8.0, lw, (255, 255, 255));
            cv.stroke_line(8.5, 8.0, 13.0, 4.0, lw, (255, 255, 255));
        }
        "lan" => {
            cv.fill_rect(2.0, 2.0, 12.0, 8.0, pal.blue);
            cv.stroke_rect(2.0, 2.0, 12.0, 8.0, lw, pal.glyph);
            cv.stroke_line(8.0, 10.0, 8.0, 14.0, lw, pal.glyph);
            cv.stroke_line(3.0, 14.0, 13.0, 14.0, lw, pal.glyph);
        }
        "new" => {
            cv.fill_rect(3.5, 2.5, 9.0, 12.0, pal.paper);
            cv.stroke_rect(3.5, 2.5, 9.0, 12.0, 0.9, pal.paper_line);
            let mut star = Vec::with_capacity(10);
            for k in 0..10 {
                let r = if k % 2 == 0 { 3.5 } else { 1.5 };
                let a = -PI / 2.0 + (k as f32) * PI / 5.0;
                star.push((12.0 + a.cos() * r, 4.0 + a.sin() * r));
            }
            cv.fill_polygon(&star, pal.yellow);
        }
        "filter" => {
            let pts = [
                (2.0, 3.0),
                (14.0, 3.0),
                (9.5, 8.5),
                (9.5, 13.5),
                (6.5, 12.0),
                (6.5, 8.5),
            ];
            cv.fill_polygon(&pts, pal.blue);
            cv.stroke_polygon(&pts, 0.9, pal.glyph);
        }
        // App Guard: a program window (sharp corners).
        "app_generic" => {
            cv.fill_rect(1.5, 2.5, 13.0, 11.0, pal.paper);
            cv.stroke_rect(1.5, 2.5, 13.0, 11.0, 0.9, pal.paper_line);
            cv.fill_rect(1.5, 2.5, 13.0, 2.5, pal.blue);
            cv.fill_rect(3.5, 7.0, 4.0, 4.5, pal.green);
            cv.stroke_line(9.0, 7.5, 12.5, 7.5, 1.0, pal.glyph);
            cv.stroke_line(9.0, 10.0, 12.5, 10.0, 1.0, pal.glyph);
        }
        // A remote host: globe with a meridian.
        "host" => {
            cv.fill_circle(8.0, 8.0, 6.5, pal.globe);
            cv.stroke_line(1.5, 8.0, 14.5, 8.0, 1.0, pal.globe_land);
            cv.stroke_line(8.0, 1.5, 8.0, 14.5, 1.0, pal.globe_land);
            cv.stroke_arc(8.0, 8.0, 6.5, 0.0, 360.0, 0.9, pal.glyph);
        }
        // Close a connection: a cut link.
        "close_conn" => {
            cv.stroke_line(2.0, 8.0, 6.0, 8.0, 2.0, pal.glyph);
            cv.stroke_line(10.0, 8.0, 14.0, 8.0, 2.0, pal.glyph);
            cv.stroke_line(6.0, 4.0, 10.0, 12.0, 1.6, pal.red);
            cv.stroke_line(10.0, 4.0, 6.0, 12.0, 1.6, pal.red);
        }
        "undo" => {
            cv.stroke_arc(9.0, 9.0, 4.5, 200.0, 450.0, 1.6, pal.blue);
            cv.fill_polygon(&[(1.5, 8.5), (5.5, 4.0), (6.5, 9.5)], pal.blue);
        }
        "properties" => {
            cv.fill_rect(3.5, 1.5, 9.0, 13.0, pal.paper);
            cv.stroke_rect(3.5, 1.5, 9.0, 13.0, 0.9, pal.paper_line);
            for i in 0..4 {
                let y = 4.5 + 2.5 * i as f32;
                cv.stroke_line(5.5, y, 10.5, y, 1.0, pal.blue);
            }
        }
        "refresh" => {
            cv.stroke_arc(8.0, 8.0, 5.0, 30.0, 290.0, 1.6, pal.green);
            cv.fill_polygon(&[(10.0, 1.5), (14.5, 5.0), (9.5, 6.5)], pal.green);
        }
        "restore" => {
            cv.stroke_arc(8.0, 8.0, 5.0, 220.0, -290.0, 1.6, pal.blue);
            cv.fill_polygon(&[(1.5, 5.0), (6.0, 1.5), (6.5, 6.5)], pal.blue);
        }
        "help" => {
            cv.fill_circle(8.0, 8.0, 6.5, pal.blue);
            let w = (255, 255, 255);
            cv.stroke_arc(8.0, 6.2, 2.0, -20.0, 200.0, 1.4, w);
            cv.stroke_line(9.8, 6.6, 8.0, 8.4, 1.4, w);
            cv.stroke_line(8.0, 8.4, 8.0, 9.6, 1.4, w);
            cv.fill_circle(8.0, 11.7, 0.95, w);
        }
        "info" => {
            cv.fill_circle(8.0, 8.0, 6.5, pal.blue);
            cv.stroke_line(8.0, 7.0, 8.0, 11.5, 1.7, (255, 255, 255));
            cv.fill_circle(8.0, 4.6, 0.95, (255, 255, 255));
        }
        "error" => {
            cv.fill_circle(8.0, 8.0, 6.5, pal.red);
            cv.stroke_line(5.5, 5.5, 10.5, 10.5, 1.7, (255, 255, 255));
            cv.stroke_line(10.5, 5.5, 5.5, 10.5, 1.7, (255, 255, 255));
        }
        "warning" => {
            cv.fill_polygon(&[(8.0, 1.5), (15.0, 14.0), (1.0, 14.0)], pal.yellow);
            cv.stroke_line(8.0, 6.0, 8.0, 10.0, 1.5, (0, 0, 0));
            cv.fill_circle(8.0, 12.2, 0.9, (0, 0, 0));
        }
        "export" => {
            cv.fill_rect(2.5, 1.5, 9.0, 12.0, pal.paper);
            cv.stroke_rect(2.5, 1.5, 9.0, 12.0, 0.9, pal.paper_line);
            cv.stroke_line(8.0, 12.0, 14.0, 12.0, 1.6, pal.green);
            cv.stroke_line(12.0, 10.0, 14.0, 12.0, 1.6, pal.green);
            cv.stroke_line(14.0, 12.0, 12.0, 14.0, 1.6, pal.green);
        }
        "import" => {
            cv.fill_rect(2.5, 1.5, 9.0, 12.0, pal.paper);
            cv.stroke_rect(2.5, 1.5, 9.0, 12.0, 0.9, pal.paper_line);
            cv.stroke_line(8.0, 12.0, 14.0, 12.0, 1.6, pal.green);
            cv.stroke_line(10.0, 10.0, 8.0, 12.0, 1.6, pal.green);
            cv.stroke_line(8.0, 12.0, 10.0, 14.0, 1.6, pal.green);
        }
        "delete" => {
            cv.stroke_line(4.0, 4.0, 12.0, 12.0, 2.0, pal.red);
            cv.stroke_line(12.0, 4.0, 4.0, 12.0, 2.0, pal.red);
        }
        "back" => {
            cv.fill_polygon(&[(3.0, 8.0), (9.0, 3.0), (9.0, 13.0)], pal.glyph);
            cv.fill_rect(8.0, 6.5, 5.0, 3.0, pal.glyph);
        }
        "back_dim" => {
            cv.fill_polygon(&[(3.0, 8.0), (9.0, 3.0), (9.0, 13.0)], pal.glyph_dim);
            cv.fill_rect(8.0, 6.5, 5.0, 3.0, pal.glyph_dim);
        }
        "forward" | "forward_dim" => {
            let col = if name == "forward" { pal.glyph } else { pal.glyph_dim };
            cv.fill_polygon(&[(13.0, 8.0), (7.0, 3.0), (7.0, 13.0)], col);
            cv.fill_rect(3.0, 6.5, 5.0, 3.0, col);
        }
        "up" => {
            cv.fill_polygon(&[(8.0, 3.0), (13.0, 9.0), (3.0, 9.0)], pal.glyph);
            cv.fill_rect(6.5, 8.0, 3.0, 5.0, pal.glyph);
        }
        "tree" => {
            cv.fill_rect(1.5, 2.5, 13.0, 11.0, pal.paper);
            cv.fill_rect(1.5, 2.5, 4.0, 11.0, pal.blue);
            cv.stroke_rect(1.5, 2.5, 13.0, 11.0, lw, pal.glyph);
            cv.stroke_line(5.5, 2.5, 5.5, 13.5, lw, pal.glyph);
        }
        "pane" => {
            cv.fill_rect(1.5, 2.5, 13.0, 11.0, pal.paper);
            cv.fill_rect(10.5, 2.5, 4.0, 11.0, pal.blue);
            cv.stroke_rect(1.5, 2.5, 13.0, 11.0, lw, pal.glyph);
            cv.stroke_line(10.5, 2.5, 10.5, 13.5, lw, pal.glyph);
        }
        "program" => {
            cv.fill_rect(1.5, 2.5, 13.0, 11.0, pal.paper);
            cv.fill_rect(1.5, 2.5, 13.0, 3.0, pal.blue);
            cv.stroke_rect(1.5, 2.5, 13.0, 11.0, 0.9, pal.glyph);
        }
        "bell" => {
            let bell_pts = [
                (8.0, 2.0),
                (11.0, 3.2),
                (12.0, 7.5),
                (13.5, 11.5),
                (2.5, 11.5),
                (4.0, 7.5),
                (5.0, 3.2),
            ];
            cv.fill_polygon(&bell_pts, pal.yellow);
            cv.stroke_polygon(&bell_pts, 1.0, pal.glyph);
            cv.fill_circle(8.0, 13.0, 1.5, pal.yellow);
            cv.stroke_circle(8.0, 13.0, 1.5, 0.8, pal.glyph, 1.0);
        }
        "public" => {
            cv.fill_circle(8.0, 8.0, 6.5, pal.globe);
            cv.fill_polygon(&[(4.5, 4.5), (7.5, 4.0), (6.5, 9.0), (4.5, 11.5), (2.5, 8.0)], pal.globe_land);
            cv.fill_polygon(&[(9.5, 8.5), (12.5, 7.5), (13.0, 10.5), (10.5, 12.0)], pal.globe_land);
            cv.stroke_circle(8.0, 8.0, 6.5, 0.8, (0x1b, 0x4f, 0x8a), 1.0);
        }
        _ => {
            cv.fill_circle(8.0, 8.0, 5.5, pal.blue);
        }
    }
    cv.into_pixmap()
}

/// Blit an RGBA8 `IconPixmap` onto a BGRA `PixelTarget`, strictly clipped to `clip`.
pub fn blit_pixmap_clipped<S: PixelTarget>(
    surf: &mut S,
    dx: i32,
    dy: i32,
    clip: UiRect,
    icon: &IconPixmap,
) {
    let icon_r = UiRect::new(dx, dy, icon.w as i32, icon.h as i32);
    let c = icon_r.intersect(clip).intersect(surface_rect(surf));
    if c.is_empty() {
        return;
    }
    let stride = surf.width() as usize;
    let dst = surf.pixels_mut();
    let iw = icon.w as usize;
    for py in c.y..c.bottom() {
        let sy = (py - dy) as usize;
        let srow = sy * iw * 4;
        let drow = (py as usize) * stride * 4;
        for px in c.x..c.right() {
            let sx = (px - dx) as usize;
            let si = srow + sx * 4;
            let a = icon.rgba[si + 3] as u32;
            if a == 0 {
                continue;
            }
            let di = drow + (px as usize) * 4;
            if di + 3 >= dst.len() {
                continue;
            }
            let r = icon.rgba[si] as u32;
            let g = icon.rgba[si + 1] as u32;
            let b = icon.rgba[si + 2] as u32;
            if a == 255 {
                dst[di] = b as u8;
                dst[di + 1] = g as u8;
                dst[di + 2] = r as u8;
                dst[di + 3] = 255;
            } else {
                let inv = 255 - a;
                dst[di] = ((b * a + dst[di] as u32 * inv + 127) / 255) as u8;
                dst[di + 1] = ((g * a + dst[di + 1] as u32 * inv + 127) / 255) as u8;
                dst[di + 2] = ((r * a + dst[di + 2] as u32 * inv + 127) / 255) as u8;
                dst[di + 3] = 255;
            }
        }
    }
}

/// Draw a crisp Code C — Titanium Neon pill toggle switch strictly clipped to `clip`.
#[allow(clippy::too_many_arguments)]
pub fn draw_toggle_switch_clipped<S: PixelTarget>(
    surf: &mut S,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    clip: UiRect,
    _scale: f32,
    on: bool,
    enabled: bool,
    hovered: bool,
    pending: bool,
    pal: &Palette,
) {
    draw_toggle_modern_clipped(
        surf,
        UiRect::new(x, y, w, h),
        clip,
        on,
        enabled,
        hovered,
        pending,
        &pal.tok,
    );
}

/// Draw a crisp rounded checkbox (14–16px logical) strictly clipped to `clip`.
#[allow(clippy::too_many_arguments)]
pub fn draw_checkbox_clipped<S: PixelTarget>(
    surf: &mut S,
    x: i32,
    y: i32,
    size: i32,
    clip: UiRect,
    checked: bool,
    enabled: bool,
    pal: &Palette,
) {
    let r = UiRect::new(x, y, size, size);
    if r.intersect(clip).is_empty() {
        return;
    }
    let rad = if pal.corner_style.is_rounded() {
        (size / 4).max(2)
    } else {
        0
    };
    let border_col = if !enabled {
        pal.disabled_text
    } else if checked {
        pal.accent
    } else {
        pal.tok.border_strong
    };
    let bg = if checked {
        if enabled { pal.accent } else { pal.disabled_text }
    } else {
        pal.field
    };
    fill_rounded_rect_clipped(surf, r, rad, clip, bg);
    stroke_rounded_rect_clipped(surf, r, rad, (size / 12).max(1), clip, border_col);
    if checked {
        let mut cv = Canvas::new(size as u32);
        let tick = if enabled { pal.tok.accent_ink } else { (255, 255, 255) };
        cv.stroke_line(3.3, 8.2, 6.5, 11.5, 2.0, tick);
        cv.stroke_line(6.5, 11.5, 12.7, 4.5, 2.0, tick);
        let pix = cv.into_pixmap();
        blit_pixmap_clipped(surf, x, y, clip, &pix);
    }
}

/// Draw a crisp radio button circle (14x14 logical) strictly clipped to `clip`.
#[allow(clippy::too_many_arguments)]
pub fn draw_radio_clipped<S: PixelTarget>(
    surf: &mut S,
    x: i32,
    y: i32,
    size: i32,
    clip: UiRect,
    checked: bool,
    enabled: bool,
    pal: &Palette,
) {
    if UiRect::new(x, y, size, size).intersect(clip).is_empty() {
        return;
    }
    let mut cv = Canvas::new(size as u32);
    let col = if !enabled {
        pal.disabled_text
    } else if checked {
        pal.accent
    } else {
        pal.tok.border_strong
    };
    cv.fill_circle(8.0, 8.0, 6.6, pal.field);
    cv.stroke_circle(8.0, 8.0, 6.4, 1.5, col, 1.0);
    if checked {
        cv.fill_circle(8.0, 8.0, 3.6, col);
    }
    let pix = cv.into_pixmap();
    blit_pixmap_clipped(surf, x, y, clip, &pix);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_vector_icons_render_non_empty() {
        let pal = Palette::from_mode(false, "#0078d7");
        let mut cache = FirewallIcons::new();
        for name in &[
            "app", "shield_uac", "shield_on", "shield_off", "shield_amber", "allow", "block",
            "allow_off", "inbound", "outbound", "wall", "monitor", "activity", "search", "plus",
            "lan", "new", "filter", "properties", "refresh", "restore", "help", "info", "export",
            "import", "delete", "back", "forward", "up", "tree", "pane", "program", "bell",
            "public",
        ] {
            let ic = cache.get(name, 32, &pal);
            assert_eq!(ic.w, 32);
            assert_eq!(ic.h, 32);
            assert!(
                ic.rgba.as_chunks::<4>().0.iter().any(|p| p[3] > 0),
                "icon {name} rendered empty"
            );
        }
    }

    /// Logo rule #1: every cell of the NFUA 3x3 emblem is a hard-edged square. All four corner
    /// pixels of each cell must be the exact, fully opaque fill (no anti-aliased rounding).
    #[test]
    fn test_admin_shield_emblem_cells_have_sharp_90_degree_corners() {
        for light in [false, true] {
            let pal = Palette::from_mode(light, "#0078d7");
            for size in [32u32, 48, 64] {
                let ic = render_admin_shield(size, &pal);
                let grid_px = ((size as f32) * 0.52).round() as i32;
                let cell = (grid_px / 4).max(1);
                let gap = (cell / 3).max(1);
                let total = cell * 3 + gap * 2;
                let x0 = (size as i32 - total) / 2;
                let y0 = ((size as f32) * 0.25).round() as i32;
                for r in 0..3 {
                    for c in 0..3 {
                        let want: Rgb = if r == 1 && c == 1 { (0xff, 0xd7, 0x00) } else { (0x38, 0xbd, 0xf8) };
                        let cx = x0 + c * (cell + gap);
                        let cy = y0 + r * (cell + gap);
                        for (px, py) in [(cx, cy), (cx + cell - 1, cy), (cx, cy + cell - 1), (cx + cell - 1, cy + cell - 1)] {
                            let off = ((py as u32 * size + px as u32) * 4) as usize;
                            let got = &ic.rgba[off..off + 4];
                            assert_eq!(
                                (got[0], got[1], got[2], got[3]),
                                (want.0, want.1, want.2, 255),
                                "size {size} cell ({r},{c}) corner ({px},{py}) is not a sharp square corner"
                            );
                        }
                    }
                }
            }
        }
    }
}
