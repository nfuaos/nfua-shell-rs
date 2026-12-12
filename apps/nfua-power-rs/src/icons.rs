//! Real CC0 Control Panel / Power icons + crisp 200% HiDPI anti-aliased line glyphs
//! matching `nfua-power/ui.py` (toolbar, breadcrumbs, monitor, moon, sun, power, lid,
//! battery, plug, info, warning, radio, checkbox, dropdown arrow).

use crate::theme::Rgb;
use nfua_common_rs::icon_loader::{self, IconLoader, IconPixmap};
use nfua_common_rs::shm_surface::ShmSurface;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, PropMode, Window};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

const CP_CTRL_16: &[u8] = include_bytes!("../assets/cp-control-panel_16.png");
const CP_CTRL_24: &[u8] = include_bytes!("../assets/cp-control-panel_24.png");
const CP_CTRL_32: &[u8] = include_bytes!("../assets/cp-control-panel_32.png");
const CP_CTRL_48: &[u8] = include_bytes!("../assets/cp-control-panel_48.png");

const CP_POWER_16: &[u8] = include_bytes!("../assets/cp-power_16.png");
const CP_POWER_32: &[u8] = include_bytes!("../assets/cp-power_32.png");
const CP_POWER_48: &[u8] = include_bytes!("../assets/cp-power_48.png");
const CP_POWER_64: &[u8] = include_bytes!("../assets/cp-power_64.png");

pub fn load_control_icon(loader: &mut IconLoader, target_px: u32) -> Option<IconPixmap> {
    if let Some(p) = loader.load("power.control", target_px) {
        return Some(p.clone());
    }
    let bytes = if target_px <= 16 {
        CP_CTRL_16
    } else if target_px <= 24 {
        CP_CTRL_24
    } else if target_px <= 32 {
        CP_CTRL_32
    } else {
        CP_CTRL_48
    };
    icon_loader::decode_png_bytes(bytes, target_px)
}

pub fn set_window_icon(conn: &RustConnection, window: Window, loader: &mut IconLoader) {
    let Ok(atom_cookie) = conn.intern_atom(false, b"_NET_WM_ICON") else {
        return;
    };
    let Ok(atom) = atom_cookie.reply().map(|r| r.atom) else {
        return;
    };
    let mut data: Vec<u32> = Vec::new();
    for (sz, bytes) in [
        (16u32, CP_POWER_16),
        (32u32, CP_POWER_32),
        (48u32, CP_POWER_48),
        (64u32, CP_POWER_64),
    ] {
        let pix = loader
            .load("power.app", sz)
            .cloned()
            .or_else(|| icon_loader::decode_png_bytes(bytes, sz));
        if let Some(p) = pix {
            data.push(p.w);
            data.push(p.h);
            for px in p.rgba.as_chunks::<4>().0 {
                let argb = ((px[3] as u32) << 24)
                    | ((px[0] as u32) << 16)
                    | ((px[1] as u32) << 8)
                    | (px[2] as u32);
                data.push(argb);
            }
        }
    }
    if !data.is_empty() {
        let _ = conn.change_property32(PropMode::REPLACE, window, atom, AtomEnum::CARDINAL, &data);
    }
}

// ------------------------------------------------------------------ Anti-aliased SDF primitives

fn blend_px(surf: &mut ShmSurface, x: i32, y: i32, rgb: Rgb, alpha: f32) {
    if alpha <= 0.002 {
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    if x < 0 || y < 0 || x >= bw || y >= bh {
        return;
    }
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u32;
    let inv = 255 - a;
    let off = ((y as usize) * (bw as usize) + (x as usize)) * 4;
    let buf = surf.pixels_mut();
    buf[off] = ((rgb.2 as u32 * a + buf[off] as u32 * inv + 127) / 255) as u8;
    buf[off + 1] = ((rgb.1 as u32 * a + buf[off + 1] as u32 * inv + 127) / 255) as u8;
    buf[off + 2] = ((rgb.0 as u32 * a + buf[off + 2] as u32 * inv + 127) / 255) as u8;
    buf[off + 3] = 255;
}

fn dist_segment(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32) -> f32 {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len2 = dx * dx + dy * dy;
    if len2 < 1e-6 {
        return ((px - x0).powi(2) + (py - y0).powi(2)).sqrt();
    }
    let t = (((px - x0) * dx + (py - y0) * dy) / len2).clamp(0.0, 1.0);
    let qx = x0 + t * dx;
    let qy = y0 + t * dy;
    ((px - qx).powi(2) + (py - qy).powi(2)).sqrt()
}

pub fn draw_line_aa(
    surf: &mut ShmSurface,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    width: f32,
    rgb: Rgb,
) {
    let half = (width * 0.5).max(0.5);
    let pad = half + 1.5;
    let min_x = (x0.min(x1) - pad).floor() as i32;
    let max_x = (x0.max(x1) + pad).ceil() as i32;
    let min_y = (y0.min(y1) - pad).floor() as i32;
    let max_y = (y0.max(y1) + pad).ceil() as i32;
    for py in min_y..=max_y {
        for px in min_x..=max_x {
            let d = dist_segment(px as f32 + 0.5, py as f32 + 0.5, x0, y0, x1, y1);
            let cov = (half + 0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_px(surf, px, py, rgb, cov);
            }
        }
    }
}

pub fn draw_circle_ring(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    radius: f32,
    stroke: f32,
    rgb: Rgb,
) {
    let half = (stroke * 0.5).max(0.5);
    let pad = radius + half + 1.5;
    let min_x = (cx - pad).floor() as i32;
    let max_x = (cx + pad).ceil() as i32;
    let min_y = (cy - pad).floor() as i32;
    let max_y = (cy + pad).ceil() as i32;
    for py in min_y..=max_y {
        for px in min_x..=max_x {
            let d = (((px as f32 + 0.5 - cx).powi(2) + (py as f32 + 0.5 - cy).powi(2)).sqrt()
                - radius)
                .abs();
            let cov = (half + 0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_px(surf, px, py, rgb, cov);
            }
        }
    }
}

pub fn draw_circle_filled(surf: &mut ShmSurface, cx: f32, cy: f32, radius: f32, rgb: Rgb) {
    let pad = radius + 1.5;
    let min_x = (cx - pad).floor() as i32;
    let max_x = (cx + pad).ceil() as i32;
    let min_y = (cy - pad).floor() as i32;
    let max_y = (cy + pad).ceil() as i32;
    for py in min_y..=max_y {
        for px in min_x..=max_x {
            let d = ((px as f32 + 0.5 - cx).powi(2) + (py as f32 + 0.5 - cy).powi(2)).sqrt();
            let cov = (radius + 0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_px(surf, px, py, rgb, cov);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_arc(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    radius: f32,
    stroke: f32,
    start_deg: f32,
    end_deg: f32,
    rgb: Rgb,
) {
    let steps = 28;
    let mut prev: Option<(f32, f32)> = None;
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let ang = (start_deg + (end_deg - start_deg) * t).to_radians();
        let x = cx + radius * ang.cos();
        let y = cy + radius * ang.sin();
        if let Some((px, py)) = prev {
            draw_line_aa(surf, px, py, x, y, stroke, rgb);
        }
        prev = Some((x, y));
    }
}

// ------------------------------------------------------------------ Specific Control Panel glyphs

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlyphKind {
    Back,
    Forward,
    Up,
    ChevronDown,
    ChevronRight,
    Refresh,
    Search,
    Monitor,
    Moon,
    Sun,
    PowerButton,
    Lid,
    Battery,
    Plug,
    Gauge,
    Leaf,
    Bolt,
    Flame,
    Info,
    Warn,
}

pub fn draw_glyph(
    surf: &mut ShmSurface,
    kind: GlyphKind,
    cx: f32,
    cy: f32,
    size: f32,
    rgb: Rgb,
) {
    let r = size * 0.44;
    let sw = (size * 0.072).max(1.1);
    match kind {
        GlyphKind::Back => {
            draw_line_aa(surf, cx - r * 0.9, cy, cx + r * 0.9, cy, sw, rgb);
            draw_line_aa(surf, cx - r * 0.9, cy, cx - r * 0.15, cy - r * 0.72, sw, rgb);
            draw_line_aa(surf, cx - r * 0.9, cy, cx - r * 0.15, cy + r * 0.72, sw, rgb);
        }
        GlyphKind::Forward => {
            draw_line_aa(surf, cx - r * 0.9, cy, cx + r * 0.9, cy, sw, rgb);
            draw_line_aa(surf, cx + r * 0.9, cy, cx + r * 0.15, cy - r * 0.72, sw, rgb);
            draw_line_aa(surf, cx + r * 0.9, cy, cx + r * 0.15, cy + r * 0.72, sw, rgb);
        }
        GlyphKind::Up => {
            draw_line_aa(surf, cx, cy - r * 0.9, cx, cy + r * 0.9, sw, rgb);
            draw_line_aa(surf, cx, cy - r * 0.9, cx - r * 0.72, cy - r * 0.15, sw, rgb);
            draw_line_aa(surf, cx, cy - r * 0.9, cx + r * 0.72, cy - r * 0.15, sw, rgb);
        }
        GlyphKind::ChevronDown => {
            let swc = (size * 0.12).max(1.2);
            draw_line_aa(surf, cx - r * 0.85, cy - r * 0.35, cx, cy + r * 0.45, swc, rgb);
            draw_line_aa(surf, cx, cy + r * 0.45, cx + r * 0.85, cy - r * 0.35, swc, rgb);
        }
        GlyphKind::ChevronRight => {
            let swc = (size * 0.12).max(1.2);
            draw_line_aa(surf, cx - r * 0.35, cy - r * 0.75, cx + r * 0.4, cy, swc, rgb);
            draw_line_aa(surf, cx + r * 0.4, cy, cx - r * 0.35, cy + r * 0.75, swc, rgb);
        }
        GlyphKind::Refresh => {
            let swr = (size * 0.068).max(1.1);
            draw_arc(surf, cx, cy, r * 0.86, swr, -40.0, 255.0, rgb);
            let ang = (-40.0f32).to_radians();
            let ax = cx + r * 0.86 * ang.cos();
            let ay = cy + r * 0.86 * ang.sin();
            draw_line_aa(surf, ax, ay, ax - r * 0.46, ay - r * 0.05, swr, rgb);
            draw_line_aa(surf, ax, ay, ax - r * 0.05, ay - r * 0.46, swr, rgb);
        }
        GlyphKind::Search => {
            let lr = r * 0.62;
            let lx = cx - r * 0.18;
            let ly = cy - r * 0.18;
            draw_circle_ring(surf, lx, ly, lr, sw, rgb);
            draw_line_aa(
                surf,
                lx + lr * 0.72,
                ly + lr * 0.72,
                cx + r * 0.85,
                cy + r * 0.85,
                sw,
                rgb,
            );
        }
        GlyphKind::Monitor => {
            let w = size * 0.82;
            let h = size * 0.56;
            let x0 = cx - w * 0.5;
            let y0 = cy - size * 0.36;
            let x1 = x0 + w;
            let y1 = y0 + h;
            draw_line_aa(surf, x0, y0, x1, y0, sw, rgb);
            draw_line_aa(surf, x1, y0, x1, y1, sw, rgb);
            draw_line_aa(surf, x1, y1, x0, y1, sw, rgb);
            draw_line_aa(surf, x0, y1, x0, y0, sw, rgb);
            // Stand
            draw_line_aa(surf, cx, y1, cx, y1 + size * 0.16, sw, rgb);
            draw_line_aa(
                surf,
                cx - size * 0.2,
                y1 + size * 0.16,
                cx + size * 0.2,
                y1 + size * 0.16,
                sw,
                rgb,
            );
        }
        GlyphKind::Moon => {
            // Crescent moon (outer arc + inner arc)
            let mr = size * 0.42;
            draw_arc(surf, cx + mr * 0.05, cy, mr, sw, -65.0, 155.0, rgb);
            draw_arc(
                surf,
                cx - mr * 0.38,
                cy - mr * 0.12,
                mr * 0.88,
                sw,
                -35.0,
                122.0,
                rgb,
            );
        }
        GlyphKind::Sun => {
            let sr = size * 0.22;
            draw_circle_ring(surf, cx, cy, sr, sw, rgb);
            for i in 0..8 {
                let ang = (i as f32 * 45.0).to_radians();
                let r0 = size * 0.33;
                let r1 = size * 0.46;
                draw_line_aa(
                    surf,
                    cx + r0 * ang.cos(),
                    cy + r0 * ang.sin(),
                    cx + r1 * ang.cos(),
                    cy + r1 * ang.sin(),
                    sw,
                    rgb,
                );
            }
        }
        GlyphKind::PowerButton => {
            let pr = size * 0.38;
            draw_arc(surf, cx, cy + size * 0.04, pr, sw, -52.0, 232.0, rgb);
            draw_line_aa(surf, cx, cy - size * 0.44, cx, cy + size * 0.02, sw, rgb);
        }
        GlyphKind::Lid => {
            let w = size * 0.72;
            let h = size * 0.48;
            let x0 = cx - w * 0.5;
            let y0 = cy - size * 0.30;
            draw_line_aa(surf, x0, y0, x0 + w, y0, sw, rgb);
            draw_line_aa(surf, x0 + w, y0, x0 + w, y0 + h, sw, rgb);
            draw_line_aa(surf, x0 + w, y0 + h, x0, y0 + h, sw, rgb);
            draw_line_aa(surf, x0, y0 + h, x0, y0, sw, rgb);
            let by = y0 + h + size * 0.1;
            draw_line_aa(surf, cx - size * 0.46, by, cx + size * 0.46, by, sw * 1.15, rgb);
        }
        GlyphKind::Battery => {
            let w = size * 0.74;
            let h = size * 0.44;
            let x0 = cx - w * 0.5 - size * 0.04;
            let y0 = cy - h * 0.5;
            draw_line_aa(surf, x0, y0, x0 + w, y0, sw, rgb);
            draw_line_aa(surf, x0 + w, y0, x0 + w, y0 + h, sw, rgb);
            draw_line_aa(surf, x0 + w, y0 + h, x0, y0 + h, sw, rgb);
            draw_line_aa(surf, x0, y0 + h, x0, y0, sw, rgb);
            // Terminal nub
            let nx = x0 + w + sw * 1.1;
            draw_line_aa(surf, nx, cy - h * 0.22, nx, cy + h * 0.22, sw * 1.4, rgb);
            // Inner charge block
            surf.fill_rect(
                (x0 + sw * 1.8).round() as i32,
                (y0 + sw * 1.8).round() as i32,
                (w * 0.52).round() as i32,
                (h - sw * 3.6).round().max(2.0) as i32,
                rgb,
            );
        }
        GlyphKind::Plug => {
            // Two prongs + plug body + cord
            let top = cy - size * 0.36;
            let mid = cy - size * 0.14;
            let bot = cy + size * 0.22;
            draw_line_aa(surf, cx - size * 0.16, top, cx - size * 0.16, mid, sw, rgb);
            draw_line_aa(surf, cx + size * 0.16, top, cx + size * 0.16, mid, sw, rgb);
            draw_line_aa(surf, cx - size * 0.28, mid, cx + size * 0.28, mid, sw, rgb);
            draw_line_aa(surf, cx - size * 0.28, mid, cx - size * 0.20, bot, sw, rgb);
            draw_line_aa(surf, cx + size * 0.28, mid, cx + size * 0.20, bot, sw, rgb);
            draw_line_aa(surf, cx - size * 0.20, bot, cx + size * 0.20, bot, sw, rgb);
            draw_line_aa(surf, cx, bot, cx, cy + size * 0.42, sw, rgb);
        }
        GlyphKind::Gauge => {
            let gr = size * 0.40;
            draw_arc(surf, cx, cy + size * 0.08, gr, sw, 145.0, 395.0, rgb);
            draw_circle_filled(surf, cx, cy + size * 0.12, (sw * 1.1).max(1.6), rgb);
            draw_line_aa(surf, cx, cy + size * 0.12, cx + gr * 0.56, cy - gr * 0.36, sw * 1.1, rgb);
        }
        GlyphKind::Leaf => {
            // Eco leaf curve + stem
            let x0 = cx - size * 0.32;
            let y0 = cy + size * 0.34;
            let x1 = cx + size * 0.34;
            let y1 = cy - size * 0.34;
            draw_line_aa(surf, x0, y0, x1, y1, sw, rgb);
            draw_arc(surf, cx - size * 0.04, cy - size * 0.04, size * 0.42, sw, -45.0, 135.0, rgb);
            draw_arc(surf, cx + size * 0.06, cy + size * 0.06, size * 0.42, sw, 135.0, 315.0, rgb);
        }
        GlyphKind::Bolt => {
            let swb = (sw * 1.15).max(1.3);
            let p0 = (cx + size * 0.08, cy - size * 0.42);
            let p1 = (cx - size * 0.24, cy + size * 0.04);
            let p2 = (cx + size * 0.04, cy + size * 0.04);
            let p3 = (cx - size * 0.08, cy + size * 0.44);
            let p4 = (cx + size * 0.24, cy - size * 0.04);
            let p5 = (cx - size * 0.02, cy - size * 0.04);
            draw_line_aa(surf, p0.0, p0.1, p1.0, p1.1, swb, rgb);
            draw_line_aa(surf, p1.0, p1.1, p2.0, p2.1, swb, rgb);
            draw_line_aa(surf, p2.0, p2.1, p3.0, p3.1, swb, rgb);
            draw_line_aa(surf, p3.0, p3.1, p4.0, p4.1, swb, rgb);
            draw_line_aa(surf, p4.0, p4.1, p5.0, p5.1, swb, rgb);
            draw_line_aa(surf, p5.0, p5.1, p0.0, p0.1, swb, rgb);
        }
        GlyphKind::Flame => {
            // Double speed / max-performance chevrons + boost diamond
            let swf = (sw * 1.2).max(1.4);
            draw_line_aa(surf, cx - size * 0.28, cy - size * 0.08, cx, cy - size * 0.36, swf, rgb);
            draw_line_aa(surf, cx, cy - size * 0.36, cx + size * 0.28, cy - size * 0.08, swf, rgb);
            draw_line_aa(surf, cx - size * 0.28, cy + size * 0.16, cx, cy - size * 0.12, swf, rgb);
            draw_line_aa(surf, cx, cy - size * 0.12, cx + size * 0.28, cy + size * 0.16, swf, rgb);
            draw_line_aa(surf, cx - size * 0.24, cy + size * 0.38, cx, cy + size * 0.14, swf, rgb);
            draw_line_aa(surf, cx, cy + size * 0.14, cx + size * 0.24, cy + size * 0.38, swf, rgb);
        }
        GlyphKind::Info => {
            let ir = size * 0.44;
            let swi = (size * 0.065).max(1.1);
            draw_circle_ring(surf, cx, cy, ir, swi, rgb);
            draw_circle_filled(surf, cx, cy - ir * 0.44, (swi * 0.62).max(1.1), rgb);
            draw_line_aa(surf, cx, cy - ir * 0.04, cx, cy + ir * 0.48, swi, rgb);
        }
        GlyphKind::Warn => {
            let tx = cx;
            let ty = cy - size * 0.42;
            let lx = cx - size * 0.44;
            let rx = cx + size * 0.44;
            let by = cy + size * 0.36;
            draw_line_aa(surf, tx, ty, rx, by, sw, rgb);
            draw_line_aa(surf, rx, by, lx, by, sw, rgb);
            draw_line_aa(surf, lx, by, tx, ty, sw, rgb);
            draw_line_aa(surf, cx, cy - size * 0.14, cx, cy + size * 0.12, sw, rgb);
            draw_circle_filled(surf, cx, cy + size * 0.24, (sw * 0.65).max(1.2), rgb);
        }
    }
}

/// Draw a Control Panel radio button matching Qt Fusion (`nfua_common.qt.marks`).
#[allow(clippy::too_many_arguments)]
pub fn draw_radio(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    scale: f32,
    checked: bool,
    enabled: bool,
    accent: Rgb,
    border: Rgb,
    disabled_border: Rgb,
    disabled_bg: Rgb,
) {
    let outer_r = 7.0 * scale;
    let sw = (1.25 * scale).max(1.0);
    if !enabled {
        draw_circle_filled(surf, cx, cy, outer_r - sw * 0.5, disabled_bg);
        draw_circle_ring(surf, cx, cy, outer_r, sw, disabled_border);
        if checked {
            draw_circle_filled(surf, cx, cy, 3.2 * scale, disabled_border);
        }
    } else if checked {
        draw_circle_ring(surf, cx, cy, outer_r, (1.4 * scale).max(1.5), accent);
        draw_circle_filled(surf, cx, cy, 3.3 * scale, accent);
    } else {
        draw_circle_ring(surf, cx, cy, outer_r, sw, border);
    }
}
