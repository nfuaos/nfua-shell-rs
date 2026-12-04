//! Anti-aliased BGRA32 vector drawing primitives and live visual icon previews
//! for NFUA Studio's flagship UI.
//!
//! IMPORTANT — NFUA 3×3 Logo Rule #1:
//! Every NFUA 3×3 square-grid emblem drawn here uses strict 90° sharp-cornered
//! `fill_rect` squares (`rx = 0`, zero rounding, zero squircle wrapper).

use crate::iconlook::{self, Family, IconFamiliesData};
use crate::theme::{hex, Palette, Rgb};
use crate::userlayer;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::shm_surface::ShmSurface;

/// Linearly blend two RGB colors by `t` in `[0.0, 1.0]`.
#[inline]
pub fn mix_rgb(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    (
        (a.0 as f32 * inv + b.0 as f32 * t).round().clamp(0.0, 255.0) as u8,
        (a.1 as f32 * inv + b.1 as f32 * t).round().clamp(0.0, 255.0) as u8,
        (a.2 as f32 * inv + b.2 as f32 * t).round().clamp(0.0, 255.0) as u8,
    )
}

#[inline]
fn blend_px(buf: &mut [u8], off: usize, rgb: Rgb, alpha: u8) {
    if alpha == 0 {
        return;
    }
    if alpha == 255 {
        buf[off] = rgb.2;
        buf[off + 1] = rgb.1;
        buf[off + 2] = rgb.0;
        buf[off + 3] = 255;
        return;
    }
    let a = alpha as u32;
    let inv = 255 - a;
    buf[off] = ((rgb.2 as u32 * a + buf[off] as u32 * inv + 127) / 255) as u8;
    buf[off + 1] = ((rgb.1 as u32 * a + buf[off + 1] as u32 * inv + 127) / 255) as u8;
    buf[off + 2] = ((rgb.0 as u32 * a + buf[off + 2] as u32 * inv + 127) / 255) as u8;
    buf[off + 3] = 255;
}

/// Signed distance to a rounded box centered at origin with half-extents `(hx, hy)` and radius `r`.
#[inline]
fn sdf_rounded_box(px: f32, py: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = px.abs() - (hx - r);
    let qy = py.abs() - (hy - r);
    let out_x = qx.max(0.0);
    let out_y = qy.max(0.0);
    (out_x * out_x + out_y * out_y).sqrt() + qx.max(qy).min(0.0) - r
}

/// Fill an anti-aliased rounded rectangle (`r = 0` delegates to fast `fill_rect`).
pub fn fill_rounded_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    r: i32,
    rgb: Rgb,
) {
    fill_rounded_rect_alpha(surf, x, y, w, h, r, rgb, 255);
}

/// Fill an anti-aliased rounded rectangle with overall opacity `alpha` (`0..=255`).
#[allow(clippy::too_many_arguments)]
pub fn fill_rounded_rect_alpha(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    r: i32,
    rgb: Rgb,
    alpha: u8,
) {
    if w <= 0 || h <= 0 || alpha == 0 {
        return;
    }
    let rad = r.max(0).min(w / 2).min(h / 2);
    if rad <= 0 {
        if alpha == 255 {
            surf.fill_rect(x, y, w, h, rgb);
        } else {
            surf.blend_rect(x, y, w, h, rgb, alpha);
        }
        return;
    }

    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = x.max(0).min(bw);
    let y0 = y.max(0).min(bh);
    let x1 = (x + w).max(0).min(bw);
    let y1 = (y + h).max(0).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    // Fast middle solid band (between top corner cap and bottom corner cap)
    let mid_y0 = (y + rad).max(y0).min(y1);
    let mid_y1 = (y + h - rad).max(mid_y0).min(y1);
    if mid_y0 < mid_y1 {
        if alpha == 255 {
            surf.fill_rect(x0, mid_y0, x1 - x0, mid_y1 - mid_y0, rgb);
        } else {
            surf.blend_rect(x0, mid_y0, x1 - x0, mid_y1 - mid_y0, rgb, alpha);
        }
    }

    let cx = x as f32 + w as f32 * 0.5;
    let cy = y as f32 + h as f32 * 0.5;
    let hx = w as f32 * 0.5;
    let hy = h as f32 * 0.5;
    let rf = rad as f32;
    let af = alpha as f32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();

    // Top and bottom cap bands
    for &(by0, by1) in &[(y0, mid_y0), (mid_y1, y1)] {
        for py in by0..by1 {
            let fy = (py as f32 + 0.5) - cy;
            let row_off = (py as usize) * stride;
            for px in x0..x1 {
                let fx = (px as f32 + 0.5) - cx;
                let d = sdf_rounded_box(fx, fy, hx, hy, rf);
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.001 {
                    let a = (cov * af).round().clamp(0.0, 255.0) as u8;
                    blend_px(buf, (row_off + px as usize) * 4, rgb, a);
                }
            }
        }
    }
}

/// Stroke an anti-aliased rounded rectangle border inside `(x, y, w, h)`.
#[allow(clippy::too_many_arguments)]
pub fn stroke_rounded_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    r: i32,
    thick: i32,
    rgb: Rgb,
) {
    if w <= 0 || h <= 0 || thick <= 0 {
        return;
    }
    let rad = r.max(0).min(w / 2).min(h / 2);
    if rad <= 0 {
        surf.stroke_rect(x, y, w, h, thick, rgb);
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = x.max(0).min(bw);
    let y0 = y.max(0).min(bh);
    let x1 = (x + w).max(0).min(bw);
    let y1 = (y + h).max(0).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let cx = x as f32 + w as f32 * 0.5;
    let cy = y as f32 + h as f32 * 0.5;
    let hx = w as f32 * 0.5;
    let hy = h as f32 * 0.5;
    let rf = rad as f32;
    let tf = thick as f32;
    let inner_x0 = x + rad + thick;
    let inner_x1 = x + w - rad - thick;
    let inner_y0 = y + rad + thick;
    let inner_y1 = y + h - rad - thick;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();

    for py in y0..y1 {
        let fy = (py as f32 + 0.5) - cy;
        let row_off = (py as usize) * stride;
        let in_mid_y = py >= inner_y0 && py < inner_y1;
        let mut px = x0;
        while px < x1 {
            if in_mid_y && px == inner_x0 && inner_x0 < inner_x1 {
                px = inner_x1;
                continue;
            }
            let fx = (px as f32 + 0.5) - cx;
            let d = sdf_rounded_box(fx, fy, hx, hy, rf);
            // Inside outer edge (d <= 0) and outside inner edge (d >= -tf)
            let outer_cov = (0.5 - d).clamp(0.0, 1.0);
            // Coverage of the inner (hole) shape, whose edge sits at d = -thick.
            let inner_cov = (0.5 - (d + tf)).clamp(0.0, 1.0);
            let cov = (outer_cov * (1.0 - inner_cov)).clamp(0.0, 1.0);
            if cov > 0.001 {
                let a = (cov * 255.0).round().clamp(0.0, 255.0) as u8;
                blend_px(buf, (row_off + px as usize) * 4, rgb, a);
            }
            px += 1;
        }
    }
}

/// Fill a rounded rectangle with a smooth diagonal linear gradient (`c0` top-left to `c1` bottom-right).
#[allow(clippy::too_many_arguments)]
pub fn fill_rounded_gradient_diag(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    r: i32,
    c0: Rgb,
    c1: Rgb,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let rad = r.max(0).min(w / 2).min(h / 2);
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = x.max(0).min(bw);
    let y0 = y.max(0).min(bh);
    let x1 = (x + w).max(0).min(bw);
    let y1 = (y + h).max(0).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let cx = x as f32 + w as f32 * 0.5;
    let cy = y as f32 + h as f32 * 0.5;
    let hx = w as f32 * 0.5;
    let hy = h as f32 * 0.5;
    let rf = rad as f32;
    let wf = (w.max(1)) as f32;
    let hf = (h.max(1)) as f32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();

    for py in y0..y1 {
        let fy = (py as f32 + 0.5) - cy;
        let ty = (py - y) as f32 / hf;
        let row_off = (py as usize) * stride;
        let in_cap = py < y + rad || py >= y + h - rad;
        for px in x0..x1 {
            let cov = if in_cap && rad > 0 {
                let fx = (px as f32 + 0.5) - cx;
                (0.5 - sdf_rounded_box(fx, fy, hx, hy, rf)).clamp(0.0, 1.0)
            } else {
                1.0
            };
            if cov > 0.001 {
                let tx = (px - x) as f32 / wf;
                let t = (tx * 0.55 + ty * 0.45).clamp(0.0, 1.0);
                let col = mix_rgb(c0, c1, t);
                let a = (cov * 255.0).round().clamp(0.0, 255.0) as u8;
                blend_px(buf, (row_off + px as usize) * 4, col, a);
            }
        }
    }
}

/// Fill a capsule pill (`radius = h / 2`).
pub fn fill_pill(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, rgb: Rgb) {
    fill_rounded_rect(surf, x, y, w, h, h / 2, rgb);
}

/// Stroke a capsule pill border (`radius = h / 2`).
pub fn stroke_pill(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, thick: i32, rgb: Rgb) {
    stroke_rounded_rect(surf, x, y, w, h, h / 2, thick, rgb);
}

/// Pixels of a screen band saved before drawing scrolled content that may spill out of its
/// viewport, so the fixed chrome around it (search bar, headers) can be put back afterwards.
pub struct SavedBand {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    rows: Vec<u8>,
}

impl SavedBand {
    /// Copy `(x, y, w, h)` (clamped to the surface) out of `surf`.
    pub fn save(surf: &ShmSurface, x: i32, y: i32, w: i32, h: i32) -> Self {
        let bw = surf.width() as i32;
        let bh = surf.height() as i32;
        let x0 = x.clamp(0, bw);
        let y0 = y.clamp(0, bh);
        let x1 = (x + w.max(0)).clamp(0, bw);
        let y1 = (y + h.max(0)).clamp(0, bh);
        let (w, h) = (x1 - x0, y1 - y0);
        let stride = bw as usize * 4;
        let buf = surf.pixels();
        let mut rows = Vec::with_capacity((w * h * 4).max(0) as usize);
        for py in y0..y1 {
            let off = py as usize * stride + x0 as usize * 4;
            rows.extend_from_slice(&buf[off..off + w as usize * 4]);
        }
        Self { x: x0, y: y0, w, h, rows }
    }

    /// Write the saved pixels back to the same place.
    pub fn restore(&self, surf: &mut ShmSurface) {
        if self.w <= 0 || self.h <= 0 {
            return;
        }
        let stride = surf.width() as usize * 4;
        let row_len = self.w as usize * 4;
        let buf = surf.pixels_mut();
        for (i, row) in self.rows.chunks_exact(row_len).enumerate() {
            let off = (self.y as usize + i) * stride + self.x as usize * 4;
            buf[off..off + row_len].copy_from_slice(row);
        }
    }
}

/// Fill an anti-aliased circle centered at `(cx, cy)` with radius `r`.
pub fn fill_circle(surf: &mut ShmSurface, cx: f32, cy: f32, r: f32, rgb: Rgb) {
    if r <= 0.25 {
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = ((cx - r - 1.0).floor() as i32).max(0).min(bw);
    let y0 = ((cy - r - 1.0).floor() as i32).max(0).min(bh);
    let x1 = ((cx + r + 1.0).ceil() as i32).max(0).min(bw);
    let y1 = ((cy + r + 1.0).ceil() as i32).max(0).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let dy = (py as f32 + 0.5) - cy;
        let row_off = (py as usize) * stride;
        for px in x0..x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (r + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.001 {
                let a = (cov * 255.0).round().clamp(0.0, 255.0) as u8;
                blend_px(buf, (row_off + px as usize) * 4, rgb, a);
            }
        }
    }
}

/// Stroke an anti-aliased circle ring centered at `(cx, cy)` with outer radius `r`.
pub fn stroke_circle(surf: &mut ShmSurface, cx: f32, cy: f32, r: f32, thick: f32, rgb: Rgb) {
    if r <= 0.25 || thick <= 0.1 {
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = ((cx - r - 1.0).floor() as i32).max(0).min(bw);
    let y0 = ((cy - r - 1.0).floor() as i32).max(0).min(bh);
    let x1 = ((cx + r + 1.0).ceil() as i32).max(0).min(bw);
    let y1 = ((cy + r + 1.0).ceil() as i32).max(0).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let inner_r = (r - thick).max(0.0);
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let dy = (py as f32 + 0.5) - cy;
        let row_off = (py as usize) * stride;
        for px in x0..x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let outer_cov = (r + 0.5 - dist).clamp(0.0, 1.0);
            let inner_cov = (inner_r + 0.5 - dist).clamp(0.0, 1.0);
            let cov = (outer_cov * (1.0 - inner_cov)).clamp(0.0, 1.0);
            if cov > 0.001 {
                let a = (cov * 255.0).round().clamp(0.0, 255.0) as u8;
                blend_px(buf, (row_off + px as usize) * 4, rgb, a);
            }
        }
    }
}

/// Draw a horizontal HSL gradient slider track inside rounded capsule `(x, y, w, h)`.
#[allow(clippy::too_many_arguments)]
pub fn fill_hsl_slider_track(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    ch: char,
    h_deg: f32,
    s_pct: f32,
    l_pct: f32,
    enabled: bool,
    disabled_col: Rgb,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    if !enabled || ch == 'a' {
        fill_pill(surf, x, y, w, h, disabled_col);
        return;
    }
    let rad = (h / 2).max(1);
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = x.max(0).min(bw);
    let y0 = y.max(0).min(bh);
    let x1 = (x + w).max(0).min(bw);
    let y1 = (y + h).max(0).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let cx = x as f32 + w as f32 * 0.5;
    let cy = y as f32 + h as f32 * 0.5;
    let hx = w as f32 * 0.5;
    let hy = h as f32 * 0.5;
    let rf = rad as f32;
    let wf = (w.max(1)) as f32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();

    for px in x0..x1 {
        let t = ((px - x) as f32 / wf).clamp(0.0, 1.0);
        let col = match ch {
            'h' => hsl_to_rgb(t * 359.0, 88.0, 54.0),
            's' => hsl_to_rgb(h_deg, t * 100.0, l_pct.clamp(22.0, 78.0)),
            'l' => hsl_to_rgb(h_deg, s_pct, t * 100.0),
            _ => disabled_col,
        };
        let fx = (px as f32 + 0.5) - cx;
        for py in y0..y1 {
            let fy = (py as f32 + 0.5) - cy;
            let cov = (0.5 - sdf_rounded_box(fx, fy, hx, hy, rf)).clamp(0.0, 1.0);
            if cov > 0.001 {
                let a = (cov * 255.0).round().clamp(0.0, 255.0) as u8;
                blend_px(buf, ((py as usize) * stride + px as usize) * 4, col, a);
            }
        }
    }
}

fn hsl_to_rgb(h_deg: f32, s_pct: f32, l_pct: f32) -> Rgb {
    let h = ((h_deg % 360.0) + 360.0) % 360.0;
    let s = (s_pct / 100.0).clamp(0.0, 1.0);
    let l = (l_pct / 100.0).clamp(0.0, 1.0);
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = l - c / 2.0;
    let (r1, g1, b1) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    (
        ((r1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

/// NFUA 3×3 Logo Rule #1: Strict 90° sharp-cornered 3×3 square grid (`rx = 0`, `fill_rect` only).
/// `colors` is row-major `[r0c0, r0c1, r0c2, r1c0, r1c1, r1c2, r2c0, r2c1, r2c2]`.
pub fn draw_nfua_3x3_grid(surf: &mut ShmSurface, x: i32, y: i32, size_px: i32, colors: [Rgb; 9]) {
    let gap = (size_px / 12).max(1);
    let sq = ((size_px - gap * 2) / 3).max(1);
    let total = sq * 3 + gap * 2;
    let x0 = x + (size_px - total) / 2;
    let y0 = y + (size_px - total) / 2;
    for r in 0..3 {
        for c in 0..3 {
            let col = colors[(r * 3 + c) as usize];
            surf.fill_rect(x0 + c * (sq + gap), y0 + r * (sq + gap), sq, sq, col);
        }
    }
}

/// Strict 90° sharp-cornered NFUA 3×3 grid for a given Start button color variant (`mono`, `esports`, `ua-dual`, `ua-left-flag`).
pub fn draw_nfua_3x3_variant(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    size_px: i32,
    variant_id: &str,
    mono_fg: Rgb,
) {
    const CYAN: Rgb = (0x38, 0xbd, 0xf8);
    const GOLD: Rgb = (0xff, 0xd7, 0x00);
    const UA_BLUE: Rgb = (0x00, 0x5b, 0xbb);
    const UA_YELLOW: Rgb = (0xff, 0xd5, 0x00);
    let colors = match variant_id {
        "mono" => [mono_fg; 9],
        "ua-dual" => [
            UA_BLUE, UA_BLUE, UA_BLUE, UA_BLUE, UA_YELLOW, UA_BLUE, UA_YELLOW, UA_YELLOW, UA_YELLOW,
        ],
        "ua-left-flag" => [
            UA_BLUE, CYAN, CYAN, UA_BLUE, GOLD, CYAN, UA_YELLOW, CYAN, CYAN,
        ],
        _ => [
            CYAN, CYAN, CYAN, CYAN, GOLD, CYAN, CYAN, CYAN, CYAN,
        ],
    };
    draw_nfua_3x3_grid(surf, x, y, size_px, colors);
}

/// Crisp vector undo curved-arrow icon inside `(x, y, sz, sz)`.
pub fn draw_undo_icon(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, col: Rgb) {
    let t = (sz / 8).max(1);
    let mid_y = y + sz * 4 / 10;
    let bot_y = y + sz * 75 / 100;
    let left_x = x + sz * 18 / 100;
    let right_x = x + sz * 82 / 100;
    // Top horizontal bar of arrow
    surf.fill_rect(left_x + t, mid_y, (right_x - left_x - t).max(2), t, col);
    // Right curve down
    surf.fill_rect(right_x - t, mid_y, t, (bot_y - mid_y).max(2), col);
    // Bottom horizontal tail
    surf.fill_rect(x + sz * 38 / 100, bot_y - t, (right_x - x - sz * 38 / 100).max(2), t, col);
    // Arrowhead pointing left at (left_x, mid_y)
    let head = (sz / 4).max(3);
    for i in 0..head {
        surf.fill_rect(left_x + i, mid_y - i, t, t, col);
        surf.fill_rect(left_x + i, mid_y + i, t, t, col);
    }
}

/// Crisp vector plus `+` icon inside `(x, y, sz, sz)`.
pub fn draw_plus_icon(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, col: Rgb) {
    let t = (sz / 7).max(2);
    let pad = (sz / 5).max(2);
    let len = (sz - pad * 2).max(4);
    surf.fill_rect(x + pad, y + (sz - t) / 2, len, t, col);
    surf.fill_rect(x + (sz - t) / 2, y + pad, t, len, col);
}

/// Crisp vector search magnifying glass icon inside `(x, y, sz, sz)`.
pub fn draw_search_icon(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, col: Rgb) {
    let r = (sz as f32 * 0.30).max(3.0);
    let cx = x as f32 + sz as f32 * 0.42;
    let cy = y as f32 + sz as f32 * 0.42;
    let thick = (sz as f32 * 0.12).max(1.4);
    stroke_circle(surf, cx, cy, r, thick, col);
    let start_x = (cx + r * 0.65).round() as i32;
    let start_y = (cy + r * 0.65).round() as i32;
    let steps = (sz / 4).max(3);
    let t = thick.round().max(1.0) as i32;
    for i in 0..steps {
        surf.fill_rect(start_x + i, start_y + i, t, t, col);
    }
}

/// Crisp vector checkmark inside `(x, y, sz, sz)`.
#[allow(dead_code)]
pub fn draw_check_icon(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, thick: i32, col: Rgb) {
    let t = thick.max(1);
    let s1 = (sz * 26 / 100).max(2);
    let s2 = (sz * 48 / 100).max(4);
    let x0 = x + sz * 18 / 100;
    let y0 = y + sz * 50 / 100;
    for i in 0..=s1 {
        surf.fill_rect(x0 + i, y0 + i, t, t, col);
    }
    let mx = x0 + s1;
    let my = y0 + s1;
    for i in 0..=s2 {
        surf.fill_rect(mx + i, my - i, t, t, col);
    }
}

/// Render a rich, live mini visual preview for an Icon Look family + selected variant.
#[allow(clippy::too_many_arguments)]
pub fn draw_icon_look_preview(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    sz: i32,
    fam: &Family,
    variant_id: Option<&str>,
    pal: &Palette,
    icons: &mut IconLoader,
    fam_data: &IconFamiliesData,
) {
    let vid = variant_id.unwrap_or("default");
    let rad = (sz / 6).max(4);
    fill_rounded_rect(surf, x, y, sz, sz, rad, pal.panel_elevated);
    stroke_rounded_rect(surf, x, y, sz, sz, rad, 1, pal.line);

    match fam.id.as_str() {
        "startbutton" => {
            // Strict 90° sharp-cornered 3×3 NFUA grid preview
            let pad = (sz / 5).max(4);
            draw_nfua_3x3_variant(surf, x + pad, y + pad, sz - pad * 2, vid, pal.text);
        }
        "folders" => {
            let (body_c, tab_c, stripe_c) = if vid == "esports" {
                ((0x1d, 0x26, 0x36), (0x26, 0x34, 0x4a), (0x38, 0xbd, 0xf8))
            } else {
                ((0xf2, 0xc3, 0x4b), (0xd8, 0xa2, 0x26), (0xff, 0xe0, 0x82))
            };
            let pad = (sz / 6).max(4);
            let fw = sz - pad * 2;
            let fh = (sz * 54 / 100).max(10);
            let fx = x + pad;
            let fy = y + sz - pad - fh;
            // Folder back tab
            fill_rounded_rect(surf, fx, fy - (sz / 7).max(3), fw * 48 / 100, (sz / 4).max(5), 2, tab_c);
            // Folder body
            fill_rounded_rect(surf, fx, fy, fw, fh, 3, body_c);
            // Accent stripe on front
            surf.fill_rect(fx + 2, fy + fh / 4, (fw - 4).max(2), (sz / 14).max(2), stripe_c);
        }
        "startcats" => {
            let cols: [Rgb; 4] = if vid == "multi" {
                [
                    (0x38, 0xbd, 0xf8),
                    (0x3d, 0xd6, 0x8c),
                    (0xf5, 0x9e, 0x0b),
                    (0xc0, 0x84, 0xfc),
                ]
            } else {
                [
                    (0x38, 0xbd, 0xf8),
                    (0x00, 0x78, 0xd7),
                    (0x00, 0x78, 0xd7),
                    (0x38, 0xbd, 0xf8),
                ]
            };
            let pad = (sz / 5).max(5);
            let gap = (sz / 12).max(2);
            let cell = ((sz - pad * 2 - gap) / 2).max(4);
            for idx in 0..4 {
                let cx = x + pad + (idx % 2) * (cell + gap);
                let cy = y + pad + (idx / 2) * (cell + gap);
                fill_rounded_rect(surf, cx, cy, cell, cell, 2, cols[idx as usize]);
            }
        }
        "settings" => {
            let cx = x as f32 + sz as f32 * 0.5;
            let cy = y as f32 + sz as f32 * 0.5;
            if vid == "sharp" {
                // Sharp geometric concentric frame + center square
                let pad = (sz / 5).max(5);
                let bw = sz - pad * 2;
                let t = (sz / 10).max(2);
                surf.stroke_rect(x + pad, y + pad, bw, bw, t, pal.accent);
                let inner = (bw / 3).max(4);
                surf.fill_rect(x + (sz - inner) / 2, y + (sz - inner) / 2, inner, inner, pal.text);
            } else {
                // Clean circular line gear/ring + center dot
                let outer_r = (sz as f32 * 0.31).max(5.0);
                let inner_r = (sz as f32 * 0.12).max(2.0);
                let thick = (sz as f32 * 0.08).max(1.5);
                stroke_circle(surf, cx, cy, outer_r, thick, pal.accent);
                fill_circle(surf, cx, cy, inner_r, pal.text);
            }
        }
        _ => {
            // Try to load a real preview icon from the variant's folder when available
            if fam.kind == "slots" {
                if let Some(fld) = iconlook::variant_folder(fam_data, fam, vid) {
                    for probe_name in ["app-settings", "app-calculator", "app-notepad", "app-taskmgr"] {
                        if let Some(p) = userlayer::find_in_source(&fld.join(probe_name), (sz - 8).max(16) as u32, false) {
                            let key = p.to_string_lossy().to_string();
                            let pic_sz = ((sz * 70 / 100).max(16)) as u32;
                            if let Some(pix) = icons.load(&key, pic_sz).cloned() {
                                let ix = x + (sz - pix.w as i32) / 2;
                                let iy = y + (sz - pix.h as i32) / 2;
                                surf.blit_icon(ix, iy, &pix);
                                return;
                            }
                        }
                    }
                }
            }
            // Stylized 2×2 mini app icon grid matching the selected variant look
            let (bg_tile, c0, c1, c2, c3, sharp) = match vid {
                "blue" => (
                    (0x10, 0x35, 0x5c),
                    (0x38, 0xbd, 0xf8),
                    (0x60, 0xa5, 0xfa),
                    (0x25, 0x63, 0xeb),
                    (0x93, 0xc5, 0xfd),
                    false,
                ),
                "carbon" => (
                    (0x18, 0x1a, 0x1f),
                    (0x4b, 0x55, 0x63),
                    (0x38, 0xbd, 0xf8),
                    (0x6b, 0x72, 0x80),
                    (0x9c, 0xa3, 0xaf),
                    false,
                ),
                "carbon-bezelless" => (
                    (0x12, 0x14, 0x18),
                    (0x38, 0xbd, 0xf8),
                    (0xe5, 0xe7, 0xeb),
                    (0x94, 0xa3, 0xb8),
                    (0x60, 0xa5, 0xfa),
                    true,
                ),
                "carbon-unified" => (
                    (0x1e, 0x22, 0x2a),
                    (0x38, 0xbd, 0xf8),
                    (0x38, 0xbd, 0xf8),
                    (0x64, 0x74, 0x8b),
                    (0x38, 0xbd, 0xf8),
                    false,
                ),
                "base" => (
                    (0x25, 0x2a, 0x34),
                    (0x3b, 0x82, 0xf6),
                    (0x10, 0xb9, 0x81),
                    (0xf5, 0x9e, 0x0b),
                    (0xef, 0x44, 0x44),
                    false,
                ),
                _ => (
                    pal.panel,
                    hex("#0078d7"),
                    (0x3d, 0xd6, 0x8c),
                    (0xf5, 0x9e, 0x0b),
                    (0x81, 0x8c, 0xf8),
                    false,
                ),
            };
            let pad = (sz / 5).max(4);
            let gap = (sz / 14).max(2);
            let cell = ((sz - pad * 2 - gap) / 2).max(4);
            let r = if sharp { 0 } else { 3 };
            for (idx, col) in [c0, c1, c2, c3].iter().enumerate() {
                let cx = x + pad + (idx as i32 % 2) * (cell + gap);
                let cy = y + pad + (idx as i32 / 2) * (cell + gap);
                fill_rounded_rect(surf, cx, cy, cell, cell, r, bg_tile);
                let ins = (cell / 4).max(2);
                fill_rounded_rect(
                    surf,
                    cx + ins,
                    cy + ins,
                    (cell - ins * 2).max(2),
                    (cell - ins * 2).max(2),
                    if sharp { 0 } else { 1 },
                    *col,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(surf: &ShmSurface, x: i32, y: i32) -> (u8, u8, u8) {
        let off = ((y as usize) * surf.width() as usize + x as usize) * 4;
        let b = surf.pixels();
        (b[off + 2], b[off + 1], b[off])
    }

    /// Regression: the inner-edge coverage had its sign flipped, so a rounded stroke
    /// painted the whole interior (solid "Active" pill, thick frames on every card).
    #[test]
    fn stroke_rounded_rect_leaves_interior_untouched() {
        let mut surf = ShmSurface::new_offscreen(120, 80);
        surf.fill_rect(0, 0, 120, 80, (0, 0, 0));
        stroke_rounded_rect(&mut surf, 10, 10, 100, 60, 12, 2, (255, 0, 0));
        // Ring pixels on each straight edge are painted.
        assert_eq!(px(&surf, 60, 10), (255, 0, 0));
        assert_eq!(px(&surf, 60, 69), (255, 0, 0));
        assert_eq!(px(&surf, 10, 40), (255, 0, 0));
        assert_eq!(px(&surf, 109, 40), (255, 0, 0));
        // Interior next to the corners and edges stays background.
        for &(x, y) in &[(20, 20), (100, 20), (20, 60), (100, 60), (60, 14), (14, 40), (60, 40)] {
            assert_eq!(px(&surf, x, y), (0, 0, 0), "interior pixel ({x},{y}) was painted");
        }
        // Outside stays background.
        assert_eq!(px(&surf, 5, 5), (0, 0, 0));
    }

    #[test]
    fn stroke_pill_is_a_ring_not_a_fill() {
        let mut surf = ShmSurface::new_offscreen(100, 40);
        surf.fill_rect(0, 0, 100, 40, (0, 0, 0));
        fill_pill(&mut surf, 10, 10, 80, 20, (0, 40, 0));
        stroke_pill(&mut surf, 10, 10, 80, 20, 2, (0, 255, 0));
        assert_eq!(px(&surf, 50, 10), (0, 255, 0));
        // Centre keeps the pill's fill colour so the badge text stays readable.
        assert_eq!(px(&surf, 50, 20), (0, 40, 0));
        assert_eq!(px(&surf, 22, 20), (0, 40, 0));
    }

    #[test]
    fn saved_band_restores_only_its_rect() {
        let mut surf = ShmSurface::new_offscreen(40, 30);
        surf.fill_rect(0, 0, 40, 30, (10, 20, 30));
        let band = SavedBand::save(&surf, 0, 0, 40, 10);
        let clamped = SavedBand::save(&surf, -5, 25, 100, 50); // spills past the surface
        surf.fill_rect(0, 0, 40, 30, (200, 0, 0));
        band.restore(&mut surf);
        clamped.restore(&mut surf);
        assert_eq!(px(&surf, 39, 9), (10, 20, 30));
        assert_eq!(px(&surf, 0, 10), (200, 0, 0));
        assert_eq!(px(&surf, 20, 29), (10, 20, 30));
    }
}
