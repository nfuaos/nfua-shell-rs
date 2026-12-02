//! Crisp HiDPI geometric outline icons for Phone Link's icon slots
//! (`phone`, `tablet`, `send`, `clipboard`, `ring`, `refresh`, `firewall`, `settings`),
//! plus user slot override support via `nfua_common_rs::icon_loader::IconLoader`.

use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::shm_surface::ShmSurface;

use crate::palette::Rgb;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconKind {
    Phone,
    Tablet,
    Send,
    Clipboard,
    Ring,
    Refresh,
    Firewall,
    Settings,
}

impl IconKind {
    pub fn slot_id(self) -> &'static str {
        match self {
            Self::Phone => "phonelink.phone",
            Self::Tablet => "phonelink.tablet",
            Self::Send => "phonelink.send",
            Self::Clipboard => "phonelink.clipboard",
            Self::Ring => "phonelink.ring",
            Self::Refresh => "phonelink.refresh",
            Self::Firewall => "phonelink.firewall",
            Self::Settings => "phonelink.settings",
        }
    }
}

/// Draw an icon at `(x, y)` with size `sz x sz` physical pixels in `color`.
/// Checks user slot overrides (`icons.json`) first, then falls back to pixel-crisp geometric outlines.
pub fn draw_icon(
    surf: &mut ShmSurface,
    loader: &mut IconLoader,
    kind: IconKind,
    x: i32,
    y: i32,
    sz: i32,
    color: Rgb,
) {
    if sz <= 4 {
        return;
    }
    if let Some(pix) = loader.load(kind.slot_id(), sz as u32).cloned() {
        surf.blit_icon(x, y, &pix);
        return;
    }
    match kind {
        IconKind::Phone => draw_phone(surf, x, y, sz, color, false),
        IconKind::Tablet => draw_phone(surf, x, y, sz, color, true),
        IconKind::Send => draw_send(surf, x, y, sz, color),
        IconKind::Clipboard => draw_clipboard(surf, x, y, sz, color),
        IconKind::Ring => draw_bell(surf, x, y, sz, color),
        IconKind::Refresh => draw_refresh(surf, x, y, sz, color),
        IconKind::Firewall => draw_shield(surf, x, y, sz, color),
        IconKind::Settings => draw_gear(surf, x, y, sz, color),
    }
}

// ---------------------------------------------------------------------------
// Low-level AA pixel & stroke helpers (directly onto ShmSurface BGRA32)
// ---------------------------------------------------------------------------

#[inline]
pub fn blend_px(surf: &mut ShmSurface, px: i32, py: i32, rgb: Rgb, alpha: u8) {
    let sw = surf.width();
    let sh = surf.height();
    if alpha == 0 || px < 0 || py < 0 || px >= sw as i32 || py >= sh as i32 {
        return;
    }
    let off = ((py as usize) * (sw as usize) + (px as usize)) * 4;
    let buf = surf.pixels_mut();
    if off + 3 >= buf.len() {
        return;
    }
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

/// Anti-aliased line segment with stroke width `w` in physical pixels.
pub fn draw_line_aa(
    surf: &mut ShmSurface,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    w: f32,
    rgb: Rgb,
) {
    let half = (w * 0.5).max(0.5);
    let min_x = (x0.min(x1) - half - 1.5).floor() as i32;
    let max_x = (x0.max(x1) + half + 1.5).ceil() as i32;
    let min_y = (y0.min(y1) - half - 1.5).floor() as i32;
    let max_y = (y0.max(y1) + half + 1.5).ceil() as i32;
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len2 = dx * dx + dy * dy;

    for py in min_y..=max_y {
        let cy = py as f32 + 0.5;
        for px in min_x..=max_x {
            let cx = px as f32 + 0.5;
            let dist = if len2 < 1e-6 {
                ((cx - x0).powi(2) + (cy - y0).powi(2)).sqrt()
            } else {
                let t = (((cx - x0) * dx + (cy - y0) * dy) / len2).clamp(0.0, 1.0);
                let proj_x = x0 + t * dx;
                let proj_y = y0 + t * dy;
                ((cx - proj_x).powi(2) + (cy - proj_y).powi(2)).sqrt()
            };
            let cov = (half + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_px(surf, px, py, rgb, (cov * 255.0).round() as u8);
            }
        }
    }
}

/// Anti-aliased circle stroke (optionally arc `[start_rad, end_rad]`).
#[allow(clippy::too_many_arguments)]
pub fn draw_arc_aa(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    r: f32,
    w: f32,
    a0: f32,
    a1: f32,
    rgb: Rgb,
) {
    let half = (w * 0.5).max(0.5);
    let min_x = (cx - r - half - 1.5).floor() as i32;
    let max_x = (cx + r + half + 1.5).ceil() as i32;
    let min_y = (cy - r - half - 1.5).floor() as i32;
    let max_y = (cy + r + half + 1.5).ceil() as i32;
    let full = (a1 - a0).abs() >= std::f32::consts::TAU - 0.01;
    let tau = std::f32::consts::TAU;

    for py in min_y..=max_y {
        let fy = py as f32 + 0.5 - cy;
        for px in min_x..=max_x {
            let fx = px as f32 + 0.5 - cx;
            let d = (fx * fx + fy * fy).sqrt();
            let ring_dist = (d - r).abs();
            if ring_dist > half + 1.0 {
                continue;
            }
            if !full {
                let mut ang = fy.atan2(fx);
                while ang < a0 {
                    ang += tau;
                }
                while ang > a0 + tau {
                    ang -= tau;
                }
                if ang > a1 {
                    continue;
                }
            }
            let cov = (half + 0.5 - ring_dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_px(surf, px, py, rgb, (cov * 255.0).round() as u8);
            }
        }
    }
}

/// Stroke-only anti-aliased rounded rectangle outline.
#[allow(clippy::too_many_arguments)]
fn stroke_rounded_rect(
    surf: &mut ShmSurface,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    stroke: f32,
    rgb: Rgb,
) {
    let r = radius.min(w * 0.5).min(h * 0.5).max(0.0);
    let half = (stroke * 0.5).max(0.5);
    let x0 = (x - half - 1.0).floor().max(0.0) as i32;
    let y0 = (y - half - 1.0).floor().max(0.0) as i32;
    let x1 = (x + w + half + 1.0).ceil().min(surf.width() as f32) as i32;
    let y1 = (y + h + half + 1.0).ceil().min(surf.height() as f32) as i32;
    let cx = x + w * 0.5;
    let cy = y + h * 0.5;
    let bx = w * 0.5 - r;
    let by = h * 0.5 - r;

    for py in y0..y1 {
        let dy = ((py as f32 + 0.5) - cy).abs() - by;
        for px in x0..x1 {
            let dx = ((px as f32 + 0.5) - cx).abs() - bx;
            let sdf = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt() + dx.max(dy).min(0.0) - r;
            let cov = (half + 0.5 - sdf.abs()).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_px(surf, px, py, rgb, (cov * 255.0).round() as u8);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Geometric outline icons
// ---------------------------------------------------------------------------

fn draw_phone(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, color: Rgb, tablet: bool) {
    let s = sz as f32;
    let stroke = (s * 0.056).max(1.4);
    let rw = if tablet { s * 0.68 } else { s * 0.52 };
    let rh = s * 0.84;
    let rx = x as f32 + (s - rw) * 0.5;
    let ry = y as f32 + (s - rh) * 0.5;
    let rad = s * 0.095;
    stroke_rounded_rect(surf, rx, ry, rw, rh, rad, stroke, color);
    // Bottom home indicator line
    let bar_w = rw * 0.28;
    let bar_y = ry + rh - s * 0.13;
    let bar_x0 = x as f32 + (s - bar_w) * 0.5;
    draw_line_aa(surf, bar_x0, bar_y, bar_x0 + bar_w, bar_y, stroke * 0.9, color);
}

fn draw_send(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, color: Rgb) {
    let s = sz as f32;
    let stroke = (s * 0.062).max(1.25);
    let x0 = x as f32 + s * 0.12;
    let y_top = y as f32 + s * 0.16;
    let y_mid = y as f32 + s * 0.50;
    let y_bot = y as f32 + s * 0.84;
    let x_tip = x as f32 + s * 0.88;
    let x_in = x as f32 + s * 0.26;
    // Outer triangle + inner crease
    draw_line_aa(surf, x0, y_top, x_tip, y_mid, stroke, color);
    draw_line_aa(surf, x_tip, y_mid, x0, y_bot, stroke, color);
    draw_line_aa(surf, x0, y_top, x_in, y_mid, stroke, color);
    draw_line_aa(surf, x0, y_bot, x_in, y_mid, stroke, color);
    draw_line_aa(surf, x_in, y_mid, x_tip * 0.72 + x_in * 0.28, y_mid, stroke * 0.85, color);
}

fn draw_clipboard(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, color: Rgb) {
    let s = sz as f32;
    let stroke = (s * 0.062).max(1.25);
    let bx = x as f32 + s * 0.20;
    let by = y as f32 + s * 0.20;
    let bw = s * 0.60;
    let bh = s * 0.68;
    stroke_rounded_rect(surf, bx, by, bw, bh, s * 0.09, stroke, color);
    // Top clip tab
    let cw = s * 0.30;
    let ch = s * 0.16;
    let cx = x as f32 + (s - cw) * 0.5;
    let cy = y as f32 + s * 0.12;
    stroke_rounded_rect(surf, cx, cy, cw, ch, s * 0.06, stroke, color);
}

fn draw_bell(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, color: Rgb) {
    let s = sz as f32;
    let stroke = (s * 0.062).max(1.25);
    let cx = x as f32 + s * 0.50;
    let dome_y = y as f32 + s * 0.42;
    let r = s * 0.24;
    // Upper dome arc (PI..2*PI)
    draw_arc_aa(
        surf,
        cx,
        dome_y,
        r,
        stroke,
        std::f32::consts::PI,
        std::f32::consts::TAU,
        color,
    );
    // Flared sides to base
    let base_y = y as f32 + s * 0.73;
    draw_line_aa(surf, cx - r, dome_y, cx - r * 1.25, base_y, stroke, color);
    draw_line_aa(surf, cx + r, dome_y, cx + r * 1.25, base_y, stroke, color);
    // Base rim
    draw_line_aa(surf, cx - r * 1.35, base_y, cx + r * 1.35, base_y, stroke, color);
    // Clapper arc at bottom
    draw_arc_aa(
        surf,
        cx,
        base_y + s * 0.02,
        s * 0.095,
        stroke,
        0.1,
        std::f32::consts::PI - 0.1,
        color,
    );
}

fn draw_refresh(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, color: Rgb) {
    let s = sz as f32;
    let stroke = (s * 0.062).max(1.25);
    let cx = x as f32 + s * 0.50;
    let cy = y as f32 + s * 0.50;
    let r = s * 0.30;
    let pi = std::f32::consts::PI;
    // Two circular arcs with small gaps
    draw_arc_aa(surf, cx, cy, r, stroke, -pi * 0.85, -pi * 0.10, color);
    draw_arc_aa(surf, cx, cy, r, stroke, pi * 0.15, pi * 0.90, color);
    // Top-right arrowhead
    let ax1 = cx + r * (-pi * 0.10).cos();
    let ay1 = cy + r * (-pi * 0.10).sin();
    draw_line_aa(surf, ax1, ay1, ax1 - s * 0.15, ay1 - s * 0.04, stroke, color);
    draw_line_aa(surf, ax1, ay1, ax1 - s * 0.03, ay1 - s * 0.16, stroke, color);
    // Bottom-left arrowhead
    let ax2 = cx + r * (pi * 0.90).cos();
    let ay2 = cy + r * (pi * 0.90).sin();
    draw_line_aa(surf, ax2, ay2, ax2 + s * 0.15, ay2 + s * 0.04, stroke, color);
    draw_line_aa(surf, ax2, ay2, ax2 + s * 0.03, ay2 + s * 0.16, stroke, color);
}

fn draw_shield(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, color: Rgb) {
    let s = sz as f32;
    let stroke = (s * 0.062).max(1.25);
    let cx = x as f32 + s * 0.50;
    let top = y as f32 + s * 0.13;
    let sh_y = y as f32 + s * 0.25;
    let mid_y = y as f32 + s * 0.56;
    let bot = y as f32 + s * 0.87;
    let hw = s * 0.31;
    // Classic shield contour
    draw_line_aa(surf, cx, top, cx - hw, sh_y, stroke, color);
    draw_line_aa(surf, cx, top, cx + hw, sh_y, stroke, color);
    draw_line_aa(surf, cx - hw, sh_y, cx - hw, mid_y, stroke, color);
    draw_line_aa(surf, cx + hw, sh_y, cx + hw, mid_y, stroke, color);
    draw_line_aa(surf, cx - hw, mid_y, cx, bot, stroke, color);
    draw_line_aa(surf, cx + hw, mid_y, cx, bot, stroke, color);
}

fn draw_gear(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, color: Rgb) {
    let s = sz as f32;
    let stroke = (s * 0.060).max(1.2);
    let cx = x as f32 + s * 0.50;
    let cy = y as f32 + s * 0.50;
    // Inner + outer ring
    draw_arc_aa(surf, cx, cy, s * 0.12, stroke, 0.0, std::f32::consts::TAU, color);
    draw_arc_aa(surf, cx, cy, s * 0.26, stroke, 0.0, std::f32::consts::TAU, color);
    // 8 teeth
    for i in 0..8 {
        let ang = (i as f32) * std::f32::consts::FRAC_PI_4;
        let x0 = cx + ang.cos() * (s * 0.27);
        let y0 = cy + ang.sin() * (s * 0.27);
        let x1 = cx + ang.cos() * (s * 0.38);
        let y1 = cy + ang.sin() * (s * 0.38);
        draw_line_aa(surf, x0, y0, x1, y1, stroke * 1.1, color);
    }
}
