//! Crisp HiDPI vector icons for System Restore matching `assets/slots.json`.
//!
//! Honors user-assigned PNG/SVG slot overrides in `~/.config/nfua/shell/icons.json`
//! via `nfua_common_rs::assets`, falling back to SDF-antialiased vector glyphs that
//! dynamically re-tint on live Dark <-> Light theme switches.

use nfua_common_rs::assets;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::shm_surface::ShmSurface;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreIcon {
    /// `restore.app` / `restore.point` — counterclockwise history arrow + clock hands.
    History,
    /// `restore.pinned` — angled pushpin.
    Pin,
    /// `restore.package` — isometric 3D package box.
    Package,
    /// `restore.undo` — curved left undo arrow.
    Undo,
    /// `restore.shield` — crisp security shield outline.
    Shield,
    /// `restore.ok` — circle with checkmark.
    OkCircle,
    /// `restore.error` — circle with X mark.
    ErrorCircle,
    /// `restore.warning` — rounded triangle with exclamation mark.
    WarningTriangle,
}

impl RestoreIcon {
    pub fn slot_id(self) -> &'static str {
        match self {
            Self::History => "restore.point",
            Self::Pin => "restore.pinned",
            Self::Package => "restore.package",
            Self::Undo => "restore.undo",
            Self::Shield => "restore.shield",
            Self::OkCircle => "restore.ok",
            Self::ErrorCircle => "restore.error",
            Self::WarningTriangle => "restore.warning",
        }
    }
}

/// Draw a restore icon into `surf` at `(x, y)` with physical size `sz x sz`, tinted to `rgb`.
pub fn draw_icon(
    surf: &mut ShmSurface,
    icons: &mut IconLoader,
    kind: RestoreIcon,
    slot_override: Option<&str>,
    pos: (i32, i32),
    sz: i32,
    rgb: (u8, u8, u8),
) {
    let (x, y) = pos;
    if sz < 6 {
        return;
    }
    let slot = slot_override.unwrap_or_else(|| kind.slot_id());
    if let Some(resolved) = assets::resolve_slot_png(slot, sz as u32, true) {
        if let Some(pix) = icons.load(&resolved.path.to_string_lossy(), sz as u32) {
            if resolved.tint {
                blit_tinted(surf, x, y, pix.w, pix.h, &pix.rgba, rgb);
            } else {
                surf.blit_icon(x, y, pix);
            }
            return;
        }
    }

    match kind {
        RestoreIcon::History => draw_history(surf, x, y, sz, rgb),
        RestoreIcon::Pin => draw_pin(surf, x, y, sz, rgb),
        RestoreIcon::Package => draw_package(surf, x, y, sz, rgb),
        RestoreIcon::Undo => draw_undo(surf, x, y, sz, rgb),
        RestoreIcon::Shield => draw_shield(surf, x, y, sz, rgb),
        RestoreIcon::OkCircle => draw_ok_circle(surf, x, y, sz, rgb),
        RestoreIcon::ErrorCircle => draw_error_circle(surf, x, y, sz, rgb),
        RestoreIcon::WarningTriangle => draw_warning_triangle(surf, x, y, sz, rgb),
    }
}

fn blit_tinted(
    surf: &mut ShmSurface,
    dx: i32,
    dy: i32,
    iw: u32,
    ih: u32,
    rgba: &[u8],
    rgb: (u8, u8, u8),
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for sy in 0..ih as i32 {
        let py = dy + sy;
        if py < 0 || py >= bh {
            continue;
        }
        for sx in 0..iw as i32 {
            let px = dx + sx;
            if px < 0 || px >= bw {
                continue;
            }
            let soff = ((sy as usize) * (iw as usize) + (sx as usize)) * 4;
            let a = rgba.get(soff + 3).copied().unwrap_or(0);
            if a == 0 {
                continue;
            }
            blend_pixel(buf, stride, px, py, rgb, a);
        }
    }
}

#[inline]
fn blend_pixel(buf: &mut [u8], stride: usize, px: i32, py: i32, rgb: (u8, u8, u8), alpha: u8) {
    if alpha == 0 {
        return;
    }
    let off = ((py as usize) * stride + (px as usize)) * 4;
    if off + 3 >= buf.len() {
        return;
    }
    if alpha == 255 {
        buf[off] = rgb.2;
        buf[off + 1] = rgb.1;
        buf[off + 2] = rgb.0;
        buf[off + 3] = 255;
    } else {
        let au = alpha as u32;
        let inv = 255 - au;
        buf[off] = ((rgb.2 as u32 * au + buf[off] as u32 * inv + 127) / 255) as u8;
        buf[off + 1] = ((rgb.1 as u32 * au + buf[off + 1] as u32 * inv + 127) / 255) as u8;
        buf[off + 2] = ((rgb.0 as u32 * au + buf[off + 2] as u32 * inv + 127) / 255) as u8;
        buf[off + 3] = 255;
    }
}

/// Evaluate SDF function in normalized `[-1.0, 1.0]` icon coordinates (`u, v`) and render AA pixels.
fn render_sdf<F>(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: (u8, u8, u8), f: F)
where
    F: Fn(f32, f32) -> f32,
{
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let inv = 2.0 / (sz as f32);
    let aa = inv * 0.9; // ~0.9px smooth AA ramp

    for ly in 0..sz {
        let py = y + ly;
        if py < 0 || py >= bh {
            continue;
        }
        let v = ((ly as f32 + 0.5) / sz as f32) * 2.0 - 1.0;
        for lx in 0..sz {
            let px = x + lx;
            if px < 0 || px >= bw {
                continue;
            }
            let u = ((lx as f32 + 0.5) / sz as f32) * 2.0 - 1.0;
            let d = f(u, v);
            if d < aa {
                let cov = ((aa - d) / (2.0 * aa)).clamp(0.0, 1.0);
                let alpha = (cov * 255.0).round() as u8;
                blend_pixel(buf, stride, px, py, rgb, alpha);
            }
        }
    }
}

#[inline]
fn dist_seg(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > 1e-8 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = pax - bax * h;
    let dy = pay - bay * h;
    (dx * dx + dy * dy).sqrt()
}

/// Distance to a circular arc centered at `(0,0)` with radius `r`, spanning `[a0, a1]` (radians,
/// where `a0 < a1` and both may span across `[-PI, 3*PI]`).
fn dist_arc(u: f32, v: f32, r: f32, a0: f32, a1: f32) -> f32 {
    let mut ang = v.atan2(u);
    while ang < a0 {
        ang += std::f32::consts::TAU;
    }
    if ang <= a1 {
        ((u * u + v * v).sqrt() - r).abs()
    } else {
        let p0x = r * a0.cos();
        let p0y = r * a0.sin();
        let p1x = r * a1.cos();
        let p1y = r * a1.sin();
        let d0 = ((u - p0x).powi(2) + (v - p0y).powi(2)).sqrt();
        let d1 = ((u - p1x).powi(2) + (v - p1y).powi(2)).sqrt();
        d0.min(d1)
    }
}

fn draw_history(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: (u8, u8, u8)) {
    let r = 0.72;
    let stroke = if sz <= 36 { 0.085 } else { 0.068 };
    // Counterclockwise circle arc from top-left (-2.42 rad = ~-139 deg) around bottom/right to top (-2.42 + 5.25 rad)
    let a_start = -2.35_f32;
    let a_end = 3.05_f32; // leaves clean gap on upper-left where arrowhead sits
    let ax = r * a_start.cos();
    let ay = r * a_start.sin();

    render_sdf(surf, x, y, sz, rgb, |u, v| {
        let d_arc = dist_arc(u, v, r, a_start, a_end) - stroke;
        // Arrowhead at (ax, ay) pointing counter-clockwise/down-left
        let d_ar1 = dist_seg(u, v, ax - 0.04, ay + 0.03, ax - 0.06, ay - 0.30) - stroke;
        let d_ar2 = dist_seg(u, v, ax - 0.04, ay + 0.03, ax + 0.29, ay + 0.04) - stroke;
        // Clock hands from center (0, 0): 12 o'clock and ~4 o'clock
        let d_h1 = dist_seg(u, v, 0.0, 0.0, 0.0, -0.40) - stroke;
        let d_h2 = dist_seg(u, v, 0.0, 0.0, 0.27, 0.16) - stroke;
        d_arc.min(d_ar1).min(d_ar2).min(d_h1).min(d_h2)
    });
}

fn draw_pin(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: (u8, u8, u8)) {
    let stroke = if sz <= 36 { 0.085 } else { 0.068 };
    render_sdf(surf, x, y, sz, rgb, |u, v| {
        // Angled pushpin pointing down-left
        let head = dist_seg(u, v, 0.05, -0.68, 0.68, -0.05) - stroke;
        let side1 = dist_seg(u, v, 0.14, -0.58, -0.18, -0.18) - stroke;
        let side2 = dist_seg(u, v, 0.58, -0.14, 0.18, 0.18) - stroke;
        let collar = dist_seg(u, v, -0.34, -0.24, 0.24, 0.34) - stroke;
        let needle = dist_seg(u, v, -0.05, 0.05, -0.66, 0.66) - stroke;
        head.min(side1).min(side2).min(collar).min(needle)
    });
}

fn draw_package(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: (u8, u8, u8)) {
    let stroke = if sz <= 36 { 0.075 } else { 0.060 };
    // Isometric cube matching fluent:box
    let top = (0.0, -0.78);
    let rt = (0.68, -0.39);
    let rb = (0.68, 0.39);
    let bot = (0.0, 0.78);
    let lb = (-0.68, 0.39);
    let lt = (-0.68, -0.39);
    let ctr = (0.0, 0.0);

    render_sdf(surf, x, y, sz, rgb, |u, v| {
        let e1 = dist_seg(u, v, top.0, top.1, rt.0, rt.1);
        let e2 = dist_seg(u, v, rt.0, rt.1, rb.0, rb.1);
        let e3 = dist_seg(u, v, rb.0, rb.1, bot.0, bot.1);
        let e4 = dist_seg(u, v, bot.0, bot.1, lb.0, lb.1);
        let e5 = dist_seg(u, v, lb.0, lb.1, lt.0, lt.1);
        let e6 = dist_seg(u, v, lt.0, lt.1, top.0, top.1);
        let c1 = dist_seg(u, v, lt.0, lt.1, ctr.0, ctr.1);
        let c2 = dist_seg(u, v, rt.0, rt.1, ctr.0, ctr.1);
        let c3 = dist_seg(u, v, ctr.0, ctr.1, bot.0, bot.1);
        let seam = dist_seg(u, v, -0.34, -0.585, 0.34, -0.195);
        e1.min(e2)
            .min(e3)
            .min(e4)
            .min(e5)
            .min(e6)
            .min(c1)
            .min(c2)
            .min(c3)
            .min(seam)
            - stroke
    });
}

fn draw_undo(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: (u8, u8, u8)) {
    let stroke = if sz <= 36 { 0.082 } else { 0.068 };
    render_sdf(surf, x, y, sz, rgb, |u, v| {
        // Curved arrow: starts top-left (-0.55, -0.22), goes right to (0.20, -0.22), U-turn radius 0.42 centered at (0.20, 0.20)
        let top_bar = dist_seg(u, v, -0.52, -0.22, 0.20, -0.22);
        let bot_bar = dist_seg(u, v, -0.15, 0.62, 0.20, 0.62);
        let arc = dist_arc(
            u - 0.20,
            v - 0.20,
            0.42,
            -std::f32::consts::FRAC_PI_2,
            std::f32::consts::FRAC_PI_2,
        );
        let ar1 = dist_seg(u, v, -0.56, -0.22, -0.22, -0.56);
        let ar2 = dist_seg(u, v, -0.56, -0.22, -0.22, 0.12);
        top_bar.min(bot_bar).min(arc).min(ar1).min(ar2) - stroke
    });
}

fn draw_shield(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: (u8, u8, u8)) {
    let stroke = if sz <= 36 { 0.080 } else { 0.065 };
    // Crisp shield outline matching fluent:shield in py_wizard_3_confirm_dark.png & py_create_dark.png
    let pts: &[(f32, f32)] = &[
        (0.0, -0.78),
        (0.62, -0.48),
        (0.60, 0.02),
        (0.46, 0.36),
        (0.24, 0.60),
        (0.0, 0.78),
        (-0.24, 0.60),
        (-0.46, 0.36),
        (-0.60, 0.02),
        (-0.62, -0.48),
    ];
    render_sdf(surf, x, y, sz, rgb, |u, v| {
        let mut best = f32::MAX;
        for i in 0..pts.len() {
            let a = pts[i];
            let b = pts[(i + 1) % pts.len()];
            best = best.min(dist_seg(u, v, a.0, a.1, b.0, b.1));
        }
        best - stroke
    });
}

fn draw_ok_circle(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: (u8, u8, u8)) {
    let stroke = if sz <= 36 { 0.080 } else { 0.065 };
    render_sdf(surf, x, y, sz, rgb, |u, v| {
        let circle = ((u * u + v * v).sqrt() - 0.76).abs();
        let c1 = dist_seg(u, v, -0.34, 0.03, -0.08, 0.29);
        let c2 = dist_seg(u, v, -0.08, 0.29, 0.38, -0.24);
        circle.min(c1).min(c2) - stroke
    });
}

fn draw_error_circle(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: (u8, u8, u8)) {
    let stroke = if sz <= 36 { 0.080 } else { 0.065 };
    render_sdf(surf, x, y, sz, rgb, |u, v| {
        let circle = ((u * u + v * v).sqrt() - 0.76).abs();
        let x1 = dist_seg(u, v, -0.30, -0.30, 0.30, 0.30);
        let x2 = dist_seg(u, v, 0.30, -0.30, -0.30, 0.30);
        circle.min(x1).min(x2) - stroke
    });
}

fn draw_warning_triangle(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: (u8, u8, u8)) {
    let stroke = if sz <= 36 { 0.075 } else { 0.062 };
    let top = (0.0, -0.68);
    let br = (0.72, 0.62);
    let bl = (-0.72, 0.62);
    render_sdf(surf, x, y, sz, rgb, |u, v| {
        let e1 = dist_seg(u, v, top.0, top.1, br.0, br.1);
        let e2 = dist_seg(u, v, br.0, br.1, bl.0, bl.1);
        let e3 = dist_seg(u, v, bl.0, bl.1, top.0, top.1);
        let tri = e1.min(e2).min(e3) - stroke;
        let stem = dist_seg(u, v, 0.0, -0.22, 0.0, 0.18) - stroke * 1.05;
        let dot = ((u * u + (v - 0.38).powi(2)).sqrt()) - stroke * 1.35;
        tri.min(stem).min(dot)
    });
}
