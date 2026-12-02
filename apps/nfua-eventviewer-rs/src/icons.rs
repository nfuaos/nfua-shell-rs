//! Crisp anti-aliased HiDPI vector icons rendered directly onto `ShmSurface`.
//!
//! Matches every severity icon, console tree icon, toolbar glyph, and Actions pane
//! glyph of `nfua-eventviewer/style.py` 1:1 at 100%–300% DPI.

use nfua_common_rs::modern_ui::{fill_rounded_rect, stroke_rounded_rect};
use nfua_common_rs::shm_surface::ShmSurface;

use crate::palette::{
    Palette, Rgb, FOLDER_BACK, FOLDER_FRONT, LEVEL_CRITICAL, LEVEL_CRITICAL_RING, LEVEL_ERROR,
    LEVEL_INFO, LEVEL_WARNING,
};

#[inline]
fn blend_pixel(buf: &mut [u8], w: i32, h: i32, x: i32, y: i32, col: Rgb, alpha: f32) {
    if x < 0 || y < 0 || x >= w || y >= h || alpha <= 0.004 {
        return;
    }
    let off = ((y as usize) * (w as usize) + (x as usize)) * 4;
    if alpha >= 0.996 {
        buf[off] = col.2;
        buf[off + 1] = col.1;
        buf[off + 2] = col.0;
        buf[off + 3] = 255;
    } else {
        let a = (alpha * 255.0).round() as u32;
        let inv = 255 - a;
        buf[off] = ((col.2 as u32 * a + buf[off] as u32 * inv + 127) / 255) as u8;
        buf[off + 1] = ((col.1 as u32 * a + buf[off + 1] as u32 * inv + 127) / 255) as u8;
        buf[off + 2] = ((col.0 as u32 * a + buf[off + 2] as u32 * inv + 127) / 255) as u8;
        buf[off + 3] = 255;
    }
}

pub fn draw_dot_aa(surf: &mut ShmSurface, cx: f32, cy: f32, r: f32, col: Rgb) {
    fill_circle_aa(surf, cx, cy, r, col);
}

fn fill_circle_aa(surf: &mut ShmSurface, cx: f32, cy: f32, r: f32, col: Rgb) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = (cx - r - 1.5).floor() as i32;
    let x1 = (cx + r + 1.5).ceil() as i32;
    let y0 = (cy - r - 1.5).floor() as i32;
    let y1 = (cy + r + 1.5).ceil() as i32;
    let buf = surf.pixels_mut();
    for py in y0..=y1 {
        let dy = (py as f32 + 0.5) - cy;
        for px in x0..=x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (r + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(buf, bw, bh, px, py, col, cov);
            }
        }
    }
}

fn stroke_circle_aa(surf: &mut ShmSurface, cx: f32, cy: f32, r: f32, stroke: f32, col: Rgb) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let half = stroke * 0.5;
    let x0 = (cx - r - half - 1.5).floor() as i32;
    let x1 = (cx + r + half + 1.5).ceil() as i32;
    let y0 = (cy - r - half - 1.5).floor() as i32;
    let y1 = (cy + r + half + 1.5).ceil() as i32;
    let buf = surf.pixels_mut();
    for py in y0..=y1 {
        let dy = (py as f32 + 0.5) - cy;
        for px in x0..=x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dist = ((dx * dx + dy * dy).sqrt() - r).abs();
            let cov = (half + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(buf, bw, bh, px, py, col, cov);
            }
        }
    }
}

fn dist_segment(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32) -> f32 {
    let vx = x1 - x0;
    let vy = y1 - y0;
    let wx = px - x0;
    let wy = py - y0;
    let len2 = vx * vx + vy * vy;
    let t = if len2 > 1e-6 {
        ((wx * vx + wy * vy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = px - (x0 + t * vx);
    let dy = py - (y0 + t * vy);
    (dx * dx + dy * dy).sqrt()
}

pub fn draw_line_aa(
    surf: &mut ShmSurface,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    stroke: f32,
    col: Rgb,
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let half = stroke * 0.5;
    let min_x = (x0.min(x1) - half - 1.5).floor() as i32;
    let max_x = (x0.max(x1) + half + 1.5).ceil() as i32;
    let min_y = (y0.min(y1) - half - 1.5).floor() as i32;
    let max_y = (y0.max(y1) + half + 1.5).ceil() as i32;
    let buf = surf.pixels_mut();
    for py in min_y..=max_y {
        let fy = py as f32 + 0.5;
        for px in min_x..=max_x {
            let fx = px as f32 + 0.5;
            let d = dist_segment(fx, fy, x0, y0, x1, y1);
            let cov = (half + 0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(buf, bw, bh, px, py, col, cov);
            }
        }
    }
}

fn fill_triangle_aa(
    surf: &mut ShmSurface,
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    col: Rgb,
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let min_x = (p0.0.min(p1.0).min(p2.0) - 1.5).floor() as i32;
    let max_x = (p0.0.max(p1.0).max(p2.0) + 1.5).ceil() as i32;
    let min_y = (p0.1.min(p1.1).min(p2.1) - 1.5).floor() as i32;
    let max_y = (p0.1.max(p1.1).max(p2.1) + 1.5).ceil() as i32;
    let edge = |a: (f32, f32), b: (f32, f32), x: f32, y: f32| -> f32 {
        (x - a.0) * (b.1 - a.1) - (y - a.1) * (b.0 - a.0)
    };
    let area = edge(p0, p1, p2.0, p2.1);
    let sign = if area >= 0.0 { 1.0 } else { -1.0 };
    let buf = surf.pixels_mut();
    for py in min_y..=max_y {
        let fy = py as f32 + 0.5;
        for px in min_x..=max_x {
            let fx = px as f32 + 0.5;
            let e0 = edge(p0, p1, fx, fy) * sign;
            let e1 = edge(p1, p2, fx, fy) * sign;
            let e2 = edge(p2, p0, fx, fy) * sign;
            let inside = e0 >= 0.0 && e1 >= 0.0 && e2 >= 0.0;
            let d0 = dist_segment(fx, fy, p0.0, p0.1, p1.0, p1.1);
            let d1 = dist_segment(fx, fy, p1.0, p1.1, p2.0, p2.1);
            let d2 = dist_segment(fx, fy, p2.0, p2.1, p0.0, p0.1);
            let d = d0.min(d1).min(d2);
            let signed = if inside { d } else { -d };
            let cov = (signed + 0.5).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(buf, bw, bh, px, py, col, cov);
            }
        }
    }
}

fn fill_capsule_aa(surf: &mut ShmSurface, x: f32, y: f32, w: f32, h: f32, col: Rgb) {
    let r = (w * 0.5).min(h * 0.5);
    let cx = x + w * 0.5;
    let y0 = y + r;
    let y1 = y + h - r;
    draw_line_aa(surf, cx, y0, cx, y1.max(y0), w, col);
}

/// Severity icon matching `style.py::level_pixmap` 1:1.
/// `level`: 1 = Critical, 2 = Error, 3 = Warning, 4 = Information.
pub fn draw_level_icon(surf: &mut ShmSurface, level: u8, x: i32, y: i32, size: i32) {
    let s = size as f32;
    let k = s / 16.0;
    let ox = x as f32;
    let oy = y as f32;
    let cx = ox + s * 0.5;
    let cy = oy + s * 0.5;

    match level {
        3 => {
            // Warning: amber triangle with dark '!'
            fill_triangle_aa(
                surf,
                (cx, oy + 1.2 * k),
                (ox + s - 0.8 * k, oy + s - 1.6 * k),
                (ox + 0.8 * k, oy + s - 1.6 * k),
                LEVEL_WARNING,
            );
            let ink = (0x1a, 0x1a, 0x1a);
            fill_capsule_aa(surf, cx - 0.9 * k, oy + 5.2 * k, 1.8 * k, 5.2 * k, ink);
            fill_circle_aa(surf, cx, oy + 12.1 * k, 1.05 * k, ink);
        }
        1 => {
            // Critical: dark red circle, pink inner ring, white '!'
            fill_circle_aa(surf, cx, cy, (s - 1.6 * k) * 0.5, LEVEL_CRITICAL);
            stroke_circle_aa(surf, cx, cy, (s - 3.6 * k) * 0.5, 1.0 * k, LEVEL_CRITICAL_RING);
            let white = (255, 255, 255);
            fill_capsule_aa(surf, cx - 1.0 * k, oy + 3.6 * k, 2.0 * k, 5.8 * k, white);
            fill_circle_aa(surf, cx, oy + 11.6 * k, 1.15 * k, white);
        }
        2 => {
            // Error: red circle with crisp white 'x'
            fill_circle_aa(surf, cx, cy, (s - 1.6 * k) * 0.5, LEVEL_ERROR);
            let d = 3.1 * k;
            let white = (255, 255, 255);
            draw_line_aa(surf, cx - d, cy - d, cx + d, cy + d, 1.7 * k, white);
            draw_line_aa(surf, cx + d, cy - d, cx - d, cy + d, 1.7 * k, white);
        }
        _ => {
            // Information: blue circle with crisp white 'i'
            fill_circle_aa(surf, cx, cy, (s - 1.6 * k) * 0.5, LEVEL_INFO);
            let white = (255, 255, 255);
            fill_circle_aa(surf, cx, oy + 4.6 * k, 1.1 * k, white);
            fill_capsule_aa(surf, cx - 0.95 * k, oy + 6.6 * k, 1.9 * k, 5.6 * k, white);
        }
    }
}

/// Root "Event Viewer (Local)" monitor + amber waveform icon.
pub fn draw_root_icon(surf: &mut ShmSurface, pal: &Palette, x: i32, y: i32, size: i32) {
    let k = size as f32 / 16.0;
    let sc = |v: f32| (v * k).round() as i32;
    let t = sc(1.0).max(1);
    // Screen fill & outline
    surf.fill_rect(x + sc(2.0), y + sc(3.0), sc(12.0), sc(8.0), pal.screen);
    surf.stroke_rect(x + sc(1.5), y + sc(2.5), sc(13.0), sc(9.0), t, pal.doc_edge);
    // Stand
    surf.fill_rect(x + sc(7.5), y + sc(11.5), t, sc(2.5), pal.doc_edge);
    surf.fill_rect(x + sc(4.5), y + sc(14.0), sc(7.0), t, pal.doc_edge);
    // Amber waveform polyline
    let pts = [
        (x as f32 + 3.0 * k, y as f32 + 9.0 * k),
        (x as f32 + 5.5 * k, y as f32 + 6.0 * k),
        (x as f32 + 8.0 * k, y as f32 + 8.0 * k),
        (x as f32 + 10.5 * k, y as f32 + 4.5 * k),
        (x as f32 + 13.0 * k, y as f32 + 7.0 * k),
    ];
    for w in pts.windows(2) {
        draw_line_aa(surf, w[0].0, w[0].1, w[1].0, w[1].1, 1.2 * k, LEVEL_WARNING);
    }
}

/// Yellow folder icon (open or closed).
pub fn draw_folder_icon(surf: &mut ShmSurface, open: bool, x: i32, y: i32, size: i32) {
    let k = size as f32 / 16.0;
    let sc = |v: f32| (v * k).round() as i32;
    // Back tab + body
    surf.fill_rect(x + sc(1.0), y + sc(3.0), sc(5.5), sc(2.0), FOLDER_BACK);
    surf.fill_rect(x + sc(1.0), y + sc(4.5), sc(14.0), sc(9.0), FOLDER_BACK);
    if open {
        // Slanted open front flap
        let rows = sc(6.5).max(3);
        let y0 = y + sc(7.0);
        for dy in 0..rows {
            let frac = dy as f32 / rows as f32;
            let lx = x + sc(3.0 - 2.0 * frac);
            let rx = x + sc(15.5 - 1.5 * frac);
            surf.fill_rect(lx, y0 + dy, (rx - lx).max(1), 1, FOLDER_FRONT);
        }
    } else {
        surf.fill_rect(x + sc(1.0), y + sc(6.0), sc(14.0), sc(7.5), FOLDER_FRONT);
    }
}

/// Log document icon (white/dark sheet + 3 horizontal lines).
pub fn draw_log_icon(surf: &mut ShmSurface, pal: &Palette, line_col: Rgb, x: i32, y: i32, size: i32) {
    let k = size as f32 / 16.0;
    let sc = |v: f32| (v * k).round() as i32;
    let t = sc(1.0).max(1);
    surf.fill_rect(x + sc(2.5), y + sc(1.5), sc(11.0), sc(13.0), pal.doc_fill);
    surf.stroke_rect(x + sc(2.5), y + sc(1.5), sc(11.0), sc(13.0), t, pal.doc_edge);
    for ly in [4.5f32, 7.5, 10.5] {
        surf.fill_rect(x + sc(4.5), y + sc(ly), sc(7.0), t, line_col);
    }
}

/// Funnel filter icon.
pub fn draw_filter_icon(surf: &mut ShmSurface, col: Rgb, x: i32, y: i32, size: i32) {
    let k = size as f32 / 16.0;
    let ox = x as f32;
    let oy = y as f32;
    let s = 1.2 * k;
    draw_line_aa(surf, ox + 2.5 * k, oy + 3.0 * k, ox + 13.5 * k, oy + 3.0 * k, s, col);
    draw_line_aa(surf, ox + 2.5 * k, oy + 3.0 * k, ox + 6.8 * k, oy + 8.2 * k, s, col);
    draw_line_aa(surf, ox + 13.5 * k, oy + 3.0 * k, ox + 9.2 * k, oy + 8.2 * k, s, col);
    draw_line_aa(surf, ox + 6.8 * k, oy + 8.2 * k, ox + 6.8 * k, oy + 13.0 * k, s, col);
    draw_line_aa(surf, ox + 9.2 * k, oy + 8.2 * k, ox + 9.2 * k, oy + 11.8 * k, s, col);
    draw_line_aa(surf, ox + 6.8 * k, oy + 13.0 * k, ox + 9.2 * k, oy + 11.8 * k, s, col);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Glyph {
    Back,
    Forward,
    PaneLeft,
    PaneRight,
    Gear,
    Refresh,
    Filter,
    Find,
    Open,
    Save,
    Power,
    Eye,
    Help,
    Page,
    Copy,
    Close,
    Sun,
    Moon,
}

pub fn draw_glyph_icon(surf: &mut ShmSurface, glyph: Glyph, col: Rgb, x: i32, y: i32, size: i32) {
    let k = size as f32 / 16.0;
    let ox = x as f32;
    let oy = y as f32;
    let s = 1.25 * k;
    match glyph {
        Glyph::Back => {
            draw_line_aa(surf, ox + 3.0 * k, oy + 8.0 * k, ox + 13.0 * k, oy + 8.0 * k, s, col);
            draw_line_aa(surf, ox + 3.0 * k, oy + 8.0 * k, ox + 7.2 * k, oy + 3.8 * k, s, col);
            draw_line_aa(surf, ox + 3.0 * k, oy + 8.0 * k, ox + 7.2 * k, oy + 12.2 * k, s, col);
        }
        Glyph::Forward => {
            draw_line_aa(surf, ox + 3.0 * k, oy + 8.0 * k, ox + 13.0 * k, oy + 8.0 * k, s, col);
            draw_line_aa(surf, ox + 13.0 * k, oy + 8.0 * k, ox + 8.8 * k, oy + 3.8 * k, s, col);
            draw_line_aa(surf, ox + 13.0 * k, oy + 8.0 * k, ox + 8.8 * k, oy + 12.2 * k, s, col);
        }
        Glyph::PaneLeft => {
            let t = (1.0 * k).round().max(1.0) as i32;
            surf.stroke_rect(x + (2.0 * k) as i32, y + (3.0 * k) as i32, (12.0 * k) as i32, (10.0 * k) as i32, t, col);
            surf.fill_rect(x + (6.0 * k) as i32, y + (3.0 * k) as i32, t, (10.0 * k) as i32, col);
            draw_line_aa(surf, ox + 10.8 * k, oy + 6.0 * k, ox + 8.5 * k, oy + 8.0 * k, s, col);
            draw_line_aa(surf, ox + 8.5 * k, oy + 8.0 * k, ox + 10.8 * k, oy + 10.0 * k, s, col);
        }
        Glyph::PaneRight => {
            let t = (1.0 * k).round().max(1.0) as i32;
            surf.stroke_rect(x + (2.0 * k) as i32, y + (3.0 * k) as i32, (12.0 * k) as i32, (10.0 * k) as i32, t, col);
            surf.fill_rect(x + (10.0 * k) as i32, y + (3.0 * k) as i32, t, (10.0 * k) as i32, col);
            draw_line_aa(surf, ox + 5.2 * k, oy + 6.0 * k, ox + 7.5 * k, oy + 8.0 * k, s, col);
            draw_line_aa(surf, ox + 7.5 * k, oy + 8.0 * k, ox + 5.2 * k, oy + 10.0 * k, s, col);
        }
        Glyph::Gear => {
            let cx = ox + 8.0 * k;
            let cy = oy + 8.0 * k;
            stroke_circle_aa(surf, cx, cy, 4.2 * k, 1.3 * k, col);
            stroke_circle_aa(surf, cx, cy, 1.8 * k, 1.1 * k, col);
            for i in 0..8 {
                let ang = (i as f32) * std::f32::consts::FRAC_PI_4;
                let x0 = cx + ang.cos() * 4.5 * k;
                let y0 = cy + ang.sin() * 4.5 * k;
                let x1 = cx + ang.cos() * 6.3 * k;
                let y1 = cy + ang.sin() * 6.3 * k;
                draw_line_aa(surf, x0, y0, x1, y1, 1.6 * k, col);
            }
        }
        Glyph::Refresh => {
            let cx = ox + 8.0 * k;
            let cy = oy + 8.0 * k;
            let r = 4.8 * k;
            let mut prev: Option<(f32, f32)> = None;
            for step in 0..=20 {
                let a = -0.35 + (step as f32 / 20.0) * (std::f32::consts::TAU * 0.78);
                let pt = (cx + a.cos() * r, cy + a.sin() * r);
                if let Some(p) = prev {
                    draw_line_aa(surf, p.0, p.1, pt.0, pt.1, 1.3 * k, col);
                }
                prev = Some(pt);
            }
            // Arrow head near top-right
            let tip = (cx + (-0.35f32).cos() * r, cy + (-0.35f32).sin() * r);
            draw_line_aa(surf, tip.0, tip.1, tip.0 - 3.2 * k, tip.1 - 0.5 * k, 1.3 * k, col);
            draw_line_aa(surf, tip.0, tip.1, tip.0 + 0.5 * k, tip.1 - 3.2 * k, 1.3 * k, col);
        }
        Glyph::Filter => draw_filter_icon(surf, col, x, y, size),
        Glyph::Find => {
            stroke_circle_aa(surf, ox + 6.8 * k, oy + 6.8 * k, 4.1 * k, 1.3 * k, col);
            draw_line_aa(surf, ox + 9.8 * k, oy + 9.8 * k, ox + 13.5 * k, oy + 13.5 * k, 1.5 * k, col);
        }
        Glyph::Open => {
            let t = (1.0 * k).round().max(1.0) as i32;
            surf.stroke_rect(x + (2.0 * k) as i32, y + (4.5 * k) as i32, (12.0 * k) as i32, (8.5 * k) as i32, t, col);
            draw_line_aa(surf, ox + 2.5 * k, oy + 4.5 * k, ox + 6.0 * k, oy + 2.5 * k, s, col);
            draw_line_aa(surf, ox + 6.0 * k, oy + 2.5 * k, ox + 8.5 * k, oy + 4.5 * k, s, col);
        }
        Glyph::Save => {
            let t = (1.0 * k).round().max(1.0) as i32;
            surf.stroke_rect(x + (2.5 * k) as i32, y + (2.5 * k) as i32, (11.0 * k) as i32, (11.0 * k) as i32, t, col);
            surf.stroke_rect(x + (4.5 * k) as i32, y + (2.5 * k) as i32, (6.0 * k) as i32, (4.0 * k) as i32, t, col);
            surf.stroke_rect(x + (4.5 * k) as i32, y + (8.5 * k) as i32, (7.0 * k) as i32, (5.0 * k) as i32, t, col);
        }
        Glyph::Power => {
            let cx = ox + 8.0 * k;
            let cy = oy + 8.4 * k;
            let r = 4.6 * k;
            let mut prev: Option<(f32, f32)> = None;
            for step in 0..=18 {
                let a = -0.95 + (step as f32 / 18.0) * (std::f32::consts::TAU - 1.25);
                let pt = (cx + a.cos() * r, cy + a.sin() * r);
                if let Some(p) = prev {
                    draw_line_aa(surf, p.0, p.1, pt.0, pt.1, 1.3 * k, col);
                }
                prev = Some(pt);
            }
            draw_line_aa(surf, cx, oy + 2.4 * k, cx, oy + 7.6 * k, 1.4 * k, col);
        }
        Glyph::Eye => {
            let cx = ox + 8.0 * k;
            let cy = oy + 8.0 * k;
            draw_line_aa(surf, ox + 2.0 * k, cy, cx, oy + 4.5 * k, s, col);
            draw_line_aa(surf, cx, oy + 4.5 * k, ox + 14.0 * k, cy, s, col);
            draw_line_aa(surf, ox + 2.0 * k, cy, cx, oy + 11.5 * k, s, col);
            draw_line_aa(surf, cx, oy + 11.5 * k, ox + 14.0 * k, cy, s, col);
            fill_circle_aa(surf, cx, cy, 2.0 * k, col);
        }
        Glyph::Help => {
            let cx = ox + 8.0 * k;
            let cy = oy + 8.0 * k;
            stroke_circle_aa(surf, cx, cy, 5.8 * k, 1.15 * k, col);
            draw_line_aa(surf, ox + 6.4 * k, oy + 5.8 * k, ox + 8.0 * k, oy + 4.6 * k, s, col);
            draw_line_aa(surf, ox + 8.0 * k, oy + 4.6 * k, ox + 9.6 * k, oy + 5.8 * k, s, col);
            draw_line_aa(surf, ox + 9.6 * k, oy + 5.8 * k, ox + 8.0 * k, oy + 8.2 * k, s, col);
            draw_line_aa(surf, ox + 8.0 * k, oy + 8.2 * k, ox + 8.0 * k, oy + 9.3 * k, s, col);
            fill_circle_aa(surf, cx, oy + 11.3 * k, 0.85 * k, col);
        }
        Glyph::Page => {
            let t = (1.0 * k).round().max(1.0) as i32;
            surf.stroke_rect(x + (3.0 * k) as i32, y + (2.0 * k) as i32, (10.0 * k) as i32, (12.0 * k) as i32, t, col);
            surf.fill_rect(x + (5.0 * k) as i32, y + (5.0 * k) as i32, (6.0 * k) as i32, t, col);
            surf.fill_rect(x + (5.0 * k) as i32, y + (8.0 * k) as i32, (6.0 * k) as i32, t, col);
            surf.fill_rect(x + (5.0 * k) as i32, y + (11.0 * k) as i32, (4.0 * k) as i32, t, col);
        }
        Glyph::Copy => {
            let t = (1.0 * k).round().max(1.0) as i32;
            surf.stroke_rect(x + (2.5 * k) as i32, y + (4.5 * k) as i32, (8.0 * k) as i32, (9.5 * k) as i32, t, col);
            surf.stroke_rect(x + (5.5 * k) as i32, y + (2.0 * k) as i32, (8.0 * k) as i32, (9.5 * k) as i32, t, col);
        }
        Glyph::Close => {
            draw_line_aa(surf, ox + 4.0 * k, oy + 4.0 * k, ox + 12.0 * k, oy + 12.0 * k, 1.3 * k, col);
            draw_line_aa(surf, ox + 12.0 * k, oy + 4.0 * k, ox + 4.0 * k, oy + 12.0 * k, 1.3 * k, col);
        }
        Glyph::Sun => {
            let cx = ox + 8.0 * k;
            let cy = oy + 8.0 * k;
            stroke_circle_aa(surf, cx, cy, 3.0 * k, 1.2 * k, col);
            for i in 0..8 {
                let ang = (i as f32) * std::f32::consts::FRAC_PI_4;
                let (sn, cs) = ang.sin_cos();
                draw_line_aa(
                    surf,
                    cx + cs * 4.7 * k,
                    cy + sn * 4.7 * k,
                    cx + cs * 6.5 * k,
                    cy + sn * 6.5 * k,
                    1.15 * k,
                    col,
                );
            }
        }
        Glyph::Moon => {
            // Crisp crescent moon: filled circle clipped by an offset cutout circle
            let bw = surf.width() as i32;
            let bh = surf.height() as i32;
            let cx = ox + 8.2 * k;
            let cy = oy + 8.0 * k;
            let r_outer = 5.2 * k;
            let cut_x = ox + 10.7 * k;
            let cut_y = oy + 6.3 * k;
            let r_cut = 4.2 * k;
            let x0 = (cx - r_outer - 1.5).floor() as i32;
            let x1 = (cx + r_outer + 1.5).ceil() as i32;
            let y0 = (cy - r_outer - 1.5).floor() as i32;
            let y1 = (cy + r_outer + 1.5).ceil() as i32;
            let buf = surf.pixels_mut();
            for py in y0..=y1 {
                let fy = py as f32 + 0.5;
                for px in x0..=x1 {
                    let fx = px as f32 + 0.5;
                    let d_out = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();
                    let cov_out = (r_outer + 0.5 - d_out).clamp(0.0, 1.0);
                    if cov_out <= 0.0 {
                        continue;
                    }
                    let d_cut = ((fx - cut_x).powi(2) + (fy - cut_y).powi(2)).sqrt();
                    let cov_cut = (r_cut + 0.5 - d_cut).clamp(0.0, 1.0);
                    let cov = (cov_out * (1.0 - cov_cut)).clamp(0.0, 1.0);
                    if cov > 0.0 {
                        blend_pixel(buf, bw, bh, px, py, col, cov);
                    }
                }
            }
        }
    }
}

pub fn draw_chevron_right(surf: &mut ShmSurface, cx: f32, cy: f32, scale: f32, col: Rgb) {
    let dx = 2.0 * scale;
    let dy = 3.5 * scale;
    let t = 1.15 * scale;
    draw_line_aa(surf, cx - dx * 0.6, cy - dy, cx + dx, cy, t, col);
    draw_line_aa(surf, cx + dx, cy, cx - dx * 0.6, cy + dy, t, col);
}

pub fn draw_chevron_down(surf: &mut ShmSurface, cx: f32, cy: f32, scale: f32, col: Rgb) {
    let dx = 3.5 * scale;
    let dy = 2.0 * scale;
    let t = 1.15 * scale;
    draw_line_aa(surf, cx - dx, cy - dy * 0.6, cx, cy + dy, t, col);
    draw_line_aa(surf, cx, cy + dy, cx + dx, cy - dy * 0.6, t, col);
}

pub fn draw_chevron_up(surf: &mut ShmSurface, cx: f32, cy: f32, scale: f32, col: Rgb) {
    let dx = 3.5 * scale;
    let dy = 2.0 * scale;
    let t = 1.15 * scale;
    draw_line_aa(surf, cx - dx, cy + dy * 0.6, cx, cy - dy, t, col);
    draw_line_aa(surf, cx, cy - dy, cx + dx, cy + dy * 0.6, t, col);
}

pub fn draw_sort_arrow(surf: &mut ShmSurface, cx: f32, cy: f32, desc: bool, scale: f32, col: Rgb) {
    let hw = 3.2 * scale;
    let hh = 2.2 * scale;
    if desc {
        // Classic console header sort triangle
        fill_triangle_aa(
            surf,
            (cx, cy - hh),
            (cx + hw, cy + hh),
            (cx - hw, cy + hh),
            col,
        );
    } else {
        fill_triangle_aa(
            surf,
            (cx - hw, cy - hh),
            (cx + hw, cy - hh),
            (cx, cy + hh),
            col,
        );
    }
}

pub fn draw_radio_button(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    scale: f32,
    checked: bool,
    pal: &Palette,
) {
    let r = 6.0 * scale;
    fill_circle_aa(surf, cx, cy, r, pal.field);
    stroke_circle_aa(
        surf,
        cx,
        cy,
        r,
        1.1 * scale,
        if checked { pal.accent } else { pal.border },
    );
    if checked {
        fill_circle_aa(surf, cx, cy, 3.0 * scale, pal.accent);
    }
}

pub fn draw_checkbox(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    size: i32,
    checked: bool,
    scale: f32,
    pal: &Palette,
) {
    let t = (1.0 * scale).round().max(1.0) as i32;
    let r = (3.0 * scale).round().max(1.0) as i32;
    if checked {
        fill_rounded_rect(surf, x, y, size, size, r, pal.accent);
        let cx = x as f32 + size as f32 * 0.42;
        let cy = y as f32 + size as f32 * 0.66;
        draw_line_aa(
            surf,
            cx - 2.6 * scale,
            cy - 2.4 * scale,
            cx,
            cy,
            1.6 * scale,
            pal.on_accent,
        );
        draw_line_aa(
            surf,
            cx,
            cy,
            cx + 4.8 * scale,
            cy - 4.8 * scale,
            1.6 * scale,
            pal.on_accent,
        );
    } else {
        fill_rounded_rect(surf, x, y, size, size, r, pal.field);
        stroke_rounded_rect(surf, x, y, size, size, r, t, pal.field_border);
    }
}
