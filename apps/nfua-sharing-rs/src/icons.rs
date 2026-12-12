//! Crisp HiDPI icons & anti-aliased geometric primitives for `nfua-sharing-rs`.
//!
//! Provides rounded cards/pills, modern pill toggle switches, folder/shared-folder,
//! person/people, warning/error/info signs, dropdown arrows, checkboxes, and the
//! shared `symbol.admin-shield` slot (with strict 90° sharp-cornered 3×3 fallback).

use crate::theme_pal::{Palette, Rgb};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::shm_surface::ShmSurface;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, PropMode, Window};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

// ---------------------------------------------------------------------------
// Anti-aliased pixel blending & rounded-rect primitives on ShmSurface
// ---------------------------------------------------------------------------

#[inline]
fn blend_px(surf: &mut ShmSurface, x: i32, y: i32, rgb: Rgb, alpha: f32) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    if x < 0 || y < 0 || x >= bw || y >= bh || alpha <= 0.002 {
        return;
    }
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u32;
    if a == 0 {
        return;
    }
    let off = ((y as usize) * (surf.width() as usize) + (x as usize)) * 4;
    let buf = surf.pixels_mut();
    if a >= 255 {
        buf[off] = rgb.2;
        buf[off + 1] = rgb.1;
        buf[off + 2] = rgb.0;
        buf[off + 3] = 255;
    } else {
        let inv = 255 - a;
        buf[off] = ((rgb.2 as u32 * a + buf[off] as u32 * inv + 127) / 255) as u8;
        buf[off + 1] = ((rgb.1 as u32 * a + buf[off + 1] as u32 * inv + 127) / 255) as u8;
        buf[off + 2] = ((rgb.0 as u32 * a + buf[off + 2] as u32 * inv + 127) / 255) as u8;
        buf[off + 3] = 255;
    }
}

/// Draw an anti-aliased filled circle centered at `(cx, cy)` with radius `r`.
pub fn fill_circle(surf: &mut ShmSurface, cx: f32, cy: f32, r: f32, rgb: Rgb) {
    fill_circle_clipped(surf, cx, cy, r, rgb, 0, surf.height() as i32);
}

/// Draw an anti-aliased filled circle clipped vertically to `[clip_top, clip_bot)`.
pub fn fill_circle_clipped(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    r: f32,
    rgb: Rgb,
    clip_top: i32,
    clip_bot: i32,
) {
    let x0 = (cx - r - 1.0).floor() as i32;
    let y0 = ((cy - r - 1.0).floor() as i32).max(clip_top);
    let x1 = (cx + r + 1.0).ceil() as i32;
    let y1 = ((cy + r + 1.0).ceil() as i32).min(clip_bot - 1);
    for py in y0..=y1 {
        for px in x0..=x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dy = (py as f32 + 0.5) - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (r + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_px(surf, px, py, rgb, cov);
            }
        }
    }
}

/// Draw an anti-aliased circle outline centered at `(cx, cy)` with radius `r` and `thickness`.
pub fn stroke_circle(surf: &mut ShmSurface, cx: f32, cy: f32, r: f32, thickness: f32, rgb: Rgb) {
    let half = (thickness * 0.5).max(0.5);
    let outer = r + half;
    let inner = (r - half).max(0.0);
    let x0 = (cx - outer - 1.5).floor() as i32;
    let y0 = (cy - outer - 1.5).floor() as i32;
    let x1 = (cx + outer + 1.5).ceil() as i32;
    let y1 = (cy + outer + 1.5).ceil() as i32;
    for py in y0..=y1 {
        for px in x0..=x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dy = (py as f32 + 0.5) - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov_out = (outer + 0.5 - dist).clamp(0.0, 1.0);
            let cov_in = (dist - inner + 0.5).clamp(0.0, 1.0);
            let cov = cov_out.min(cov_in);
            if cov > 0.0 {
                blend_px(surf, px, py, rgb, cov);
            }
        }
    }
}

/// Draw an anti-aliased filled rounded rectangle clipped vertically to `[clip_top, clip_bot)`.
#[allow(clippy::too_many_arguments)]
pub fn fill_rounded_rect_clipped(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: f32,
    rgb: Rgb,
    clip_top: i32,
    clip_bot: i32,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let y0 = y.max(clip_top);
    let y1 = (y + h).min(clip_bot);
    if y1 <= y0 {
        return;
    }
    let r = radius.clamp(0.0, (w.min(h) as f32) * 0.5);
    if r <= 0.5 {
        surf.fill_rect(x, y0, w, y1 - y0, rgb);
        return;
    }

    let r_i = ((r.ceil() as i32) + 1).min(w / 2).min(h / 2);
    let hx = w as f32 * 0.5;
    let hy = h as f32 * 0.5;
    let cx = x as f32 + hx;
    let cy = y as f32 + hy;
    let bx = hx - r;
    let by = hy - r;

    // Fast-path flat interior band
    let mid_y0 = (y + r_i).max(y0);
    let mid_y1 = (y + h - r_i).min(y1);
    if mid_y1 > mid_y0 {
        surf.fill_rect(x, mid_y0, w, mid_y1 - mid_y0, rgb);
    }

    // Top and bottom corner bands: flat middle + SDF corners
    let bands = [
        (y0, (y + r_i).min(y1)),
        ((y + h - r_i).max(y0), y1),
    ];
    let mid_x = x + r_i;
    let mid_w = (w - r_i * 2).max(0);
    for (by0, by1) in bands {
        if by1 <= by0 {
            continue;
        }
        if mid_w > 0 {
            surf.fill_rect(mid_x, by0, mid_w, by1 - by0, rgb);
        }
        for py in by0..by1 {
            let fy = py as f32 + 0.5;
            let qy = (fy - cy).abs() - by;
            for span in [(x, x + r_i), (x + w - r_i, x + w)] {
                for px_i in span.0..span.1 {
                    let fx = px_i as f32 + 0.5;
                    let qx = (fx - cx).abs() - bx;
                    let d = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r;
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    if cov > 0.0 {
                        blend_px(surf, px_i, py, rgb, cov);
                    }
                }
            }
        }
    }
}

/// Draw an anti-aliased rounded rectangle border clipped vertically to `[clip_top, clip_bot)`.
#[allow(clippy::too_many_arguments)]
pub fn stroke_rounded_rect_clipped(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: f32,
    thickness: i32,
    rgb: Rgb,
    clip_top: i32,
    clip_bot: i32,
) {
    let t = thickness.max(1);
    if w <= 0 || h <= 0 {
        return;
    }
    let y0 = y.max(clip_top);
    let y1 = (y + h).min(clip_bot);
    if y1 <= y0 {
        return;
    }
    let r = radius.clamp(0.0, (w.min(h) as f32) * 0.5);
    if r <= 0.5 {
        // Clipped sharp stroke
        let ty0 = y.max(clip_top);
        let ty1 = (y + t).min(clip_bot);
        if ty1 > ty0 {
            surf.fill_rect(x, ty0, w, ty1 - ty0, rgb);
        }
        let by0 = (y + h - t).max(clip_top);
        let by1 = (y + h).min(clip_bot);
        if by1 > by0 {
            surf.fill_rect(x, by0, w, by1 - by0, rgb);
        }
        surf.fill_rect(x, y0, t, y1 - y0, rgb);
        surf.fill_rect(x + w - t, y0, t, y1 - y0, rgb);
        return;
    }

    let r_i = ((r.ceil() as i32) + t + 1).min(w / 2).min(h / 2);
    let hx = w as f32 * 0.5;
    let hy = h as f32 * 0.5;
    let cx = x as f32 + hx;
    let cy = y as f32 + hy;
    let bx = hx - r;
    let by = hy - r;
    let tf = t as f32;

    // Flat horizontal edges between corners
    let mid_x = x + r_i;
    let mid_w = (w - r_i * 2).max(0);
    if mid_w > 0 {
        let ty0 = y.max(clip_top);
        let ty1 = (y + t).min(clip_bot);
        if ty1 > ty0 {
            surf.fill_rect(mid_x, ty0, mid_w, ty1 - ty0, rgb);
        }
        let by0 = (y + h - t).max(clip_top);
        let by1 = (y + h).min(clip_bot);
        if by1 > by0 {
            surf.fill_rect(mid_x, by0, mid_w, by1 - by0, rgb);
        }
    }

    // Flat vertical edges between corners
    let mid_y0 = (y + r_i).max(y0);
    let mid_y1 = (y + h - r_i).min(y1);
    if mid_y1 > mid_y0 {
        surf.fill_rect(x, mid_y0, t, mid_y1 - mid_y0, rgb);
        surf.fill_rect(x + w - t, mid_y0, t, mid_y1 - mid_y0, rgb);
    }

    // Four anti-aliased rounded corners
    let bands = [
        (y0, (y + r_i).min(y1)),
        ((y + h - r_i).max(y0), y1),
    ];
    for (by0, by1) in bands {
        if by1 <= by0 {
            continue;
        }
        for py in by0..by1 {
            let fy = py as f32 + 0.5;
            let qy = (fy - cy).abs() - by;
            for span in [(x, x + r_i), (x + w - r_i, x + w)] {
                for px_i in span.0..span.1 {
                    let fx = px_i as f32 + 0.5;
                    let qx = (fx - cx).abs() - bx;
                    let d = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r;
                    let cov_out = (0.5 - d).clamp(0.0, 1.0);
                    let cov_in = (0.5 - (d + tf)).clamp(0.0, 1.0);
                    let ring = (cov_out - cov_in).max(0.0);
                    if ring > 0.0 {
                        blend_px(surf, px_i, py, rgb, ring);
                    }
                }
            }
        }
    }
}

/// Draw a sleek modern pill toggle switch (accented blue track + white knob on right when ON,
/// muted gray track + white knob on left when OFF), clipped vertically to `[clip_top, clip_bot)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_toggle_switch_clipped(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    on: bool,
    enabled: bool,
    hovered: bool,
    pal: &Palette,
    clip_top: i32,
    clip_bot: i32,
) {
    if w <= 0 || h <= 0 || y + h <= clip_top || y >= clip_bot {
        return;
    }
    let rounded = pal.corner_style.is_rounded();
    let r = if rounded { h as f32 * 0.5 } else { 0.0 };
    let track_col = if !enabled {
        if on {
            // Muted accent blend when disabled + ON
            (
                ((pal.accent.0 as u16 + pal.toggle_off.0 as u16) / 2) as u8,
                ((pal.accent.1 as u16 + pal.toggle_off.1 as u16) / 2) as u8,
                ((pal.accent.2 as u16 + pal.toggle_off.2 as u16) / 2) as u8,
            )
        } else {
            pal.indicator_disabled_border
        }
    } else if on {
        if hovered { pal.accent_hover } else { pal.accent }
    } else if hovered {
        pal.toggle_off_hover
    } else {
        pal.toggle_off
    };

    fill_rounded_rect_clipped(surf, x, y, w, h, r, track_col, clip_top, clip_bot);

    let pad = (h as f32 * 0.14).max(2.0);
    let knob_r = (r - pad).max(3.0);
    let knob_cx = if on {
        (x + w) as f32 - pad - knob_r
    } else {
        x as f32 + pad + knob_r
    };
    let knob_cy = y as f32 + r;
    let knob_col = if enabled && on {
        nfua_common_rs::theme::contrast_ink(track_col)
    } else if enabled {
        pal.toggle_off_knob
    } else if pal.light {
        (0xf4, 0xf6, 0xf9)
    } else {
        (0xaa, 0xb0, 0xbc)
    };
    if rounded {
        fill_circle_clipped(surf, knob_cx, knob_cy, knob_r, knob_col, clip_top, clip_bot);
    } else {
        let pad_i = (h / 8).max(2);
        let ksz = (h - pad_i * 2).max(4);
        let kx = if on { x + w - pad_i - ksz } else { x + pad_i };
        fill_rounded_rect_clipped(surf, kx, y + pad_i, ksz, ksz, 0.0, knob_col, clip_top, clip_bot);
    }
}

/// Draw an anti-aliased line segment from `(x0, y0)` to `(x1, y1)` with width `thickness`.
pub fn draw_line(
    surf: &mut ShmSurface,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    thickness: f32,
    rgb: Rgb,
) {
    let half = (thickness * 0.5).max(0.5);
    let min_x = x0.min(x1) - half - 1.5;
    let max_x = x0.max(x1) + half + 1.5;
    let min_y = y0.min(y1) - half - 1.5;
    let max_y = y0.max(y1) + half + 1.5;
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len2 = dx * dx + dy * dy;
    for py in (min_y.floor() as i32)..=(max_y.ceil() as i32) {
        for px in (min_x.floor() as i32)..=(max_x.ceil() as i32) {
            let cx = px as f32 + 0.5;
            let cy = py as f32 + 0.5;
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
                blend_px(surf, px, py, rgb, cov);
            }
        }
    }
}

/// Draw an anti-aliased filled triangle.
fn fill_triangle(
    surf: &mut ShmSurface,
    a: (f32, f32),
    b: (f32, f32),
    c: (f32, f32),
    rgb: Rgb,
) {
    let min_x = a.0.min(b.0).min(c.0).floor() as i32 - 1;
    let max_x = a.0.max(b.0).max(c.0).ceil() as i32 + 1;
    let min_y = a.1.min(b.1).min(c.1).floor() as i32 - 1;
    let max_y = a.1.max(b.1).max(c.1).ceil() as i32 + 1;

    let edge = |p: (f32, f32), q: (f32, f32), r: (f32, f32)| -> f32 {
        (r.0 - p.0) * (q.1 - p.1) - (r.1 - p.1) * (q.0 - p.0)
    };
    let area = edge(a, b, c);
    if area.abs() < 1e-4 {
        return;
    }
    let sign = area.signum();
    let len_ab = ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt().max(1.0);
    let len_bc = ((c.0 - b.0).powi(2) + (c.1 - b.1).powi(2)).sqrt().max(1.0);
    let len_ca = ((a.0 - c.0).powi(2) + (a.1 - c.1).powi(2)).sqrt().max(1.0);

    for py in min_y..=max_y {
        for px in min_x..=max_x {
            let p = (px as f32 + 0.5, py as f32 + 0.5);
            let d1 = sign * edge(a, b, p) / len_ab;
            let d2 = sign * edge(b, c, p) / len_bc;
            let d3 = sign * edge(c, a, p) / len_ca;
            let d = d1.min(d2).min(d3);
            let cov = (d + 0.5).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_px(surf, px, py, rgb, cov);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Application & widget icons
// ---------------------------------------------------------------------------

pub fn draw_folder(surf: &mut ShmSurface, x: i32, y: i32, n: i32, pal: &Palette) {
    let nf = n as f32;
    let xf = x as f32;
    let yf = y as f32;
    let stroke = (nf / 32.0).max(1.0);
    let x0 = (xf + nf * 0.04).round() as i32;
    let x_tab = (xf + nf * 0.42).round() as i32;
    let x1 = (xf + nf * 0.96).round() as i32;
    let y_top = (yf + nf * 0.22).round() as i32;
    let y_mid = (yf + nf * 0.30).round() as i32;
    let y_front = (yf + nf * 0.38).round() as i32;
    let y_bot = (yf + nf * 0.86).round() as i32;

    surf.fill_rect(x0, y_top, (x_tab - x0).max(1), (y_mid - y_top + 1).max(1), pal.folder_back);
    surf.fill_rect(x0, y_mid, (x1 - x0).max(1), (y_bot - y_mid).max(1), pal.folder_back);
    let st = stroke.round() as i32;
    surf.stroke_rect(x0, y_mid, (x1 - x0).max(1), (y_bot - y_mid).max(1), st, pal.folder_dark);
    surf.fill_rect(x0, y_top, (x_tab - x0).max(1), st, pal.folder_dark);
    surf.fill_rect(x0, y_top, st, (y_mid - y_top + st).max(1), pal.folder_dark);
    draw_line(
        surf,
        xf + nf * 0.38,
        yf + nf * 0.22,
        xf + nf * 0.46,
        yf + nf * 0.30,
        stroke,
        pal.folder_dark,
    );
    surf.fill_rect(x0, y_front, (x1 - x0).max(1), (y_bot - y_front).max(1), pal.folder);
    surf.stroke_rect(x0, y_front, (x1 - x0).max(1), (y_bot - y_front).max(1), st, pal.folder_dark);
}

fn draw_person_in(
    surf: &mut ShmSurface,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    fill: Rgb,
    outline: Rgb,
) {
    let st = (w / 18.0).max(1.0);
    let head_r = w * 0.20;
    let head_cx = x + w * 0.50;
    let head_cy = y + h * 0.26;
    fill_circle(surf, head_cx, head_cy, head_r, fill);
    stroke_circle(surf, head_cx, head_cy, head_r, st, outline);

    let cx = x + w * 0.50;
    let base_y = y + h * 0.96;
    let rx = w * 0.42;
    let ry = h * 0.40;
    let x0 = (cx - rx - 1.0).floor() as i32;
    let x1 = (cx + rx + 1.0).ceil() as i32;
    let y0 = (base_y - ry - 1.0).floor() as i32;
    let y1 = base_y.ceil() as i32;
    for py in y0..=y1 {
        let fy = py as f32 + 0.5;
        if fy > base_y {
            continue;
        }
        for px in x0..=x1 {
            let fx = px as f32 + 0.5;
            let nx = (fx - cx) / rx.max(1.0);
            let ny = (base_y - fy) / ry.max(1.0);
            let d = (nx * nx + ny * ny).sqrt();
            if d <= 1.05 {
                let cov = ((1.0 - d) * rx.min(ry) + 0.5).clamp(0.0, 1.0);
                let is_border = (1.0 - d) * rx.min(ry) < st || (base_y - fy) < st;
                blend_px(surf, px, py, if is_border { outline } else { fill }, cov);
            }
        }
    }
}

pub fn draw_shared_folder(surf: &mut ShmSurface, x: i32, y: i32, n: i32, pal: &Palette) {
    draw_folder(surf, x, y, n, pal);
    let nf = n as f32;
    let xf = x as f32;
    let yf = y as f32;
    draw_person_in(
        surf,
        xf + nf * 0.02,
        yf + nf * 0.48,
        nf * 0.34,
        nf * 0.50,
        pal.person,
        pal.person_dark,
    );
    draw_person_in(
        surf,
        xf + nf * 0.22,
        yf + nf * 0.52,
        nf * 0.32,
        nf * 0.46,
        pal.person,
        pal.person_dark,
    );
}

pub fn draw_person(surf: &mut ShmSurface, x: i32, y: i32, n: i32, pal: &Palette) {
    let nf = n as f32;
    draw_person_in(
        surf,
        x as f32 + nf * 0.12,
        y as f32 + nf * 0.04,
        nf * 0.76,
        nf * 0.92,
        pal.person,
        pal.person_dark,
    );
}

pub fn draw_people(surf: &mut ShmSurface, x: i32, y: i32, n: i32, pal: &Palette) {
    let nf = n as f32;
    draw_person_in(
        surf,
        x as f32,
        y as f32 + nf * 0.08,
        nf * 0.62,
        nf * 0.84,
        pal.person_dark,
        pal.person_dark,
    );
    draw_person_in(
        surf,
        x as f32 + nf * 0.36,
        y as f32 + nf * 0.18,
        nf * 0.62,
        nf * 0.80,
        pal.person,
        pal.person_dark,
    );
}

pub fn draw_warning_sign(surf: &mut ShmSurface, x: i32, y: i32, n: i32) {
    let nf = n as f32;
    let xf = x as f32;
    let yf = y as f32;
    let top = (xf + nf * 0.50, yf + nf * 0.06);
    let br = (xf + nf * 0.96, yf + nf * 0.92);
    let bl = (xf + nf * 0.04, yf + nf * 0.92);
    fill_triangle(surf, top, br, bl, (0xf7, 0xc6, 0x00));
    let st = (nf / 20.0).max(1.0);
    let bdr = (0x8a, 0x61, 0x00);
    draw_line(surf, top.0, top.1, br.0, br.1, st, bdr);
    draw_line(surf, br.0, br.1, bl.0, bl.1, st, bdr);
    draw_line(surf, bl.0, bl.1, top.0, top.1, st, bdr);
    let mark_w = (nf / 9.0).max(1.5);
    draw_line(
        surf,
        xf + nf * 0.50,
        yf + nf * 0.36,
        xf + nf * 0.50,
        yf + nf * 0.62,
        mark_w,
        (0, 0, 0),
    );
    fill_circle(surf, xf + nf * 0.50, yf + nf * 0.78, mark_w * 0.62, (0, 0, 0));
}

pub fn draw_error_sign(surf: &mut ShmSurface, x: i32, y: i32, n: i32) {
    let nf = n as f32;
    let xf = x as f32;
    let yf = y as f32;
    fill_circle(surf, xf + nf * 0.5, yf + nf * 0.5, nf * 0.46, (0xe8, 0x11, 0x23));
    let st = (nf / 8.0).max(1.5);
    draw_line(
        surf,
        xf + nf * 0.33,
        yf + nf * 0.33,
        xf + nf * 0.67,
        yf + nf * 0.67,
        st,
        (0xff, 0xff, 0xff),
    );
    draw_line(
        surf,
        xf + nf * 0.67,
        yf + nf * 0.33,
        xf + nf * 0.33,
        yf + nf * 0.67,
        st,
        (0xff, 0xff, 0xff),
    );
}

pub fn draw_info_sign(surf: &mut ShmSurface, x: i32, y: i32, n: i32) {
    let nf = n as f32;
    let xf = x as f32;
    let yf = y as f32;
    fill_circle(surf, xf + nf * 0.5, yf + nf * 0.5, nf * 0.46, (0x1a, 0x73, 0xd9));
    let st = (nf / 8.0).max(1.5);
    draw_line(
        surf,
        xf + nf * 0.50,
        yf + nf * 0.45,
        xf + nf * 0.50,
        yf + nf * 0.74,
        st,
        (0xff, 0xff, 0xff),
    );
    fill_circle(
        surf,
        xf + nf * 0.50,
        yf + nf * 0.28,
        st * 0.60,
        (0xff, 0xff, 0xff),
    );
}

pub fn draw_small_arrow(surf: &mut ShmSurface, x: i32, y: i32, n: i32, down: bool, rgb: Rgb) {
    let nf = n as f32;
    let xf = x as f32;
    let yf = y as f32;
    let st = (nf / 7.5).max(1.2);
    let (y_side, y_mid) = if down {
        (yf + nf * 0.34, yf + nf * 0.66)
    } else {
        (yf + nf * 0.66, yf + nf * 0.34)
    };
    draw_line(surf, xf + nf * 0.20, y_side, xf + nf * 0.50, y_mid, st, rgb);
    draw_line(surf, xf + nf * 0.50, y_mid, xf + nf * 0.80, y_side, st, rgb);
}

/// Draw the admin shield icon (real `symbol.admin-shield` slot if available, else
/// crisp NFUA shield with strict 90° sharp-corner 3×3 emblem inside).
pub fn draw_admin_shield(
    surf: &mut ShmSurface,
    icons: &mut IconLoader,
    x: i32,
    y: i32,
    n: i32,
    pal: &Palette,
) {
    if let Some(pix) = icons.load("symbol.admin-shield", n.max(16) as u32) {
        let cloned = pix.clone();
        surf.blit_icon(x, y, &cloned);
        return;
    }
    // Crisp vector fallback: strict 90° sharp-corner 3x3 NFUA grid inside shield box
    let pad = (n / 12).max(1);
    let inner = (n - 2 * pad).max(6);
    surf.fill_rect(x + pad, y + pad, inner, inner, (0x1a, 0x26, 0x3a));
    surf.stroke_rect(x + pad, y + pad, inner, inner, (n / 16).max(1), pal.shield_blue);
    let grid_pad = (n / 5).max(2);
    let grid_sz = (n - 2 * grid_pad).max(6);
    nfua_common_rs::dialogs::draw_nfua_logo_3x3(surf, x + grid_pad, y + grid_pad, grid_sz);
}

/// Draw a crisp square checkbox at `(x, y)` of size `sz`.
#[allow(clippy::too_many_arguments)]
pub fn draw_checkbox(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    sz: i32,
    checked: bool,
    enabled: bool,
    hovered: bool,
    pal: &Palette,
) {
    let st = (sz / 12).max(1);
    let r = if pal.corner_style.is_rounded() {
        (sz as f32 * 0.20).min(4.0)
    } else {
        0.0
    };
    let bh = surf.height() as i32;
    if checked {
        let fill = if enabled {
            if hovered { pal.accent_hover } else { pal.accent }
        } else {
            pal.indicator_disabled_border
        };
        fill_rounded_rect_clipped(surf, x, y, sz, sz, r, fill, 0, bh);
        let tick = if enabled { pal.accent_ink } else { pal.frame };
        let sf = sz as f32;
        let xf = x as f32;
        let yf = y as f32;
        let lw = (sf / 7.5).max(1.5);
        draw_line(
            surf,
            xf + sf * 0.22,
            yf + sf * 0.52,
            xf + sf * 0.43,
            yf + sf * 0.74,
            lw,
            tick,
        );
        draw_line(
            surf,
            xf + sf * 0.43,
            yf + sf * 0.74,
            xf + sf * 0.80,
            yf + sf * 0.28,
            lw,
            tick,
        );
    } else {
        let bg = if enabled {
            pal.indicator_bg
        } else {
            pal.indicator_disabled_bg
        };
        let bdr = if !enabled {
            pal.indicator_disabled_border
        } else if hovered {
            pal.accent
        } else {
            pal.indicator_border
        };
        fill_rounded_rect_clipped(surf, x, y, sz, sz, r, bg, 0, bh);
        stroke_rounded_rect_clipped(surf, x, y, sz, sz, r, st, bdr, 0, bh);
    }
}

/// Upload `_NET_WM_ICON` to `win` using `sharing.app` slot or `nfua-sharing` theme icon.
pub fn set_window_icon(conn: &RustConnection, win: Window, icons: &mut IconLoader) {
    let Ok(atom_rep) = conn.intern_atom(false, b"_NET_WM_ICON") else {
        return;
    };
    let Ok(atom) = atom_rep.reply().map(|r| r.atom) else {
        return;
    };
    let Some(pix) = icons.load_any(&["sharing.app", "nfua-sharing", "folder-publicshare"], 32) else {
        return;
    };
    let mut data: Vec<u32> = Vec::with_capacity(2 + (pix.w * pix.h) as usize);
    data.push(pix.w);
    data.push(pix.h);
    for px in pix.rgba.as_chunks::<4>().0 {
        let r = px[0] as u32;
        let g = px[1] as u32;
        let b = px[2] as u32;
        let a = px[3] as u32;
        data.push((a << 24) | (r << 16) | (g << 8) | b);
    }
    let _ = conn.change_property32(PropMode::REPLACE, win, atom, AtomEnum::CARDINAL, &data);
}
