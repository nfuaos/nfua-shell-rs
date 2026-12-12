//! Anti-aliased 2D drawing primitives on `ShmSurface` BGRA32 buffers for crisp HiDPI UI,
//! layered cleanly atop `nfua_common_rs::modern_ui`.

use nfua_common_rs::modern_ui::{fill_rounded_rect, fill_rounded_rect_alpha, mix_rgb, stroke_rounded_rect};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};

use crate::theme::Rgb;

#[inline]
fn blend_pixel(buf: &mut [u8], idx: usize, rgb: Rgb, alpha: u8) {
    if alpha == 0 || idx + 3 >= buf.len() {
        return;
    }
    if alpha == 255 {
        buf[idx] = rgb.2;
        buf[idx + 1] = rgb.1;
        buf[idx + 2] = rgb.0;
        buf[idx + 3] = 255;
        return;
    }
    let a = alpha as u32;
    let inv = 255 - a;
    let dst_a = buf[idx + 3] as u32;
    buf[idx] = ((rgb.2 as u32 * a + buf[idx] as u32 * inv + 127) / 255) as u8;
    buf[idx + 1] = ((rgb.1 as u32 * a + buf[idx + 1] as u32 * inv + 127) / 255) as u8;
    buf[idx + 2] = ((rgb.0 as u32 * a + buf[idx + 2] as u32 * inv + 127) / 255) as u8;
    buf[idx + 3] = if dst_a == 255 {
        255
    } else {
        (a + (dst_a * inv + 127) / 255).min(255) as u8
    };
}

/// Draw a C6 Titanium Neon elevated armor card with custom fill and clean uniform rounded border.
#[allow(clippy::too_many_arguments)]
pub fn draw_armor_card(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    bg: Rgb,
    border: Rgb,
    border_w: i32,
    _specular_top: bool,
    _is_light: bool,
) {
    let bw = border_w.max(1);
    fill_rounded_rect(surf, x, y, w, h, radius, bg);
    stroke_rounded_rect(surf, x, y, w, h, radius, bw, border);
}

#[inline]
fn box_blur_h(src: &[u8], dst: &mut [u8], w: usize, h: usize, radius: usize) {
    let r = radius as isize;
    let win = (radius * 2 + 1) as u32;
    let half = win / 2;
    let w_is = w as isize;
    for y in 0..h {
        let row = y * w * 4;
        let mut sb: u32 = 0;
        let mut sg: u32 = 0;
        let mut sr: u32 = 0;
        for dx in -r..=r {
            let sx = dx.clamp(0, w_is - 1) as usize;
            let idx = row + sx * 4;
            sb += src[idx] as u32;
            sg += src[idx + 1] as u32;
            sr += src[idx + 2] as u32;
        }
        for x in 0..w {
            let out_idx = row + x * 4;
            dst[out_idx] = ((sb + half) / win) as u8;
            dst[out_idx + 1] = ((sg + half) / win) as u8;
            dst[out_idx + 2] = ((sr + half) / win) as u8;
            dst[out_idx + 3] = 255;

            let rem_x = (x as isize - r).clamp(0, w_is - 1) as usize;
            let add_x = (x as isize + r + 1).clamp(0, w_is - 1) as usize;
            let ri = row + rem_x * 4;
            let ai = row + add_x * 4;
            sb = sb + src[ai] as u32 - src[ri] as u32;
            sg = sg + src[ai + 1] as u32 - src[ri + 1] as u32;
            sr = sr + src[ai + 2] as u32 - src[ri + 2] as u32;
        }
    }
}

#[inline]
fn box_blur_v(src: &[u8], dst: &mut [u8], w: usize, h: usize, radius: usize) {
    let r = radius as isize;
    let win = (radius * 2 + 1) as u32;
    let half = win / 2;
    let h_is = h as isize;
    let stride = w * 4;
    for x in 0..w {
        let col_off = x * 4;
        let mut sb: u32 = 0;
        let mut sg: u32 = 0;
        let mut sr: u32 = 0;
        for dy in -r..=r {
            let sy = dy.clamp(0, h_is - 1) as usize;
            let idx = sy * stride + col_off;
            sb += src[idx] as u32;
            sg += src[idx + 1] as u32;
            sr += src[idx + 2] as u32;
        }
        for y in 0..h {
            let out_idx = y * stride + col_off;
            dst[out_idx] = ((sb + half) / win) as u8;
            dst[out_idx + 1] = ((sg + half) / win) as u8;
            dst[out_idx + 2] = ((sr + half) / win) as u8;
            dst[out_idx + 3] = 255;

            let rem_y = (y as isize - r).clamp(0, h_is - 1) as usize;
            let add_y = (y as isize + r + 1).clamp(0, h_is - 1) as usize;
            let ri = rem_y * stride + col_off;
            let ai = add_y * stride + col_off;
            sb = sb + src[ai] as u32 - src[ri] as u32;
            sg = sg + src[ai + 1] as u32 - src[ri + 1] as u32;
            sr = sr + src[ai + 2] as u32 - src[ri + 2] as u32;
        }
    }
}

/// Fast O(W*H) 2-pass separable frosted glass blur on a BGRA32 buffer, forcing opaque alpha (`255`).
pub fn frosted_blur_bgra(src: &[u8], w: u32, h: u32, radius: usize) -> Vec<u8> {
    let uw = w as usize;
    let uh = h as usize;
    let needed = uw.saturating_mul(uh).saturating_mul(4);
    if uw == 0 || uh == 0 || src.len() < needed {
        return Vec::new();
    }
    let mut out = vec![255u8; needed];
    out.copy_from_slice(&src[..needed]);
    if radius == 0 {
        for px in out.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        return out;
    }
    let mut tmp = vec![255u8; needed];
    let r1 = radius.clamp(1, 24);
    let r2 = ((radius * 2) / 3).clamp(1, 16);
    box_blur_h(&out, &mut tmp, uw, uh, r1);
    box_blur_v(&tmp, &mut out, uw, uh, r1);
    box_blur_h(&out, &mut tmp, uw, uh, r2);
    box_blur_v(&tmp, &mut out, uw, uh, r2);
    out
}

/// Blend `col` at `alpha` directly over the raw blurred `src_bg` pixels inside a rounded rectangle
/// (so nested tiles avoid double-darkening atop an already-darkened chassis), falling back cleanly
/// to solid/alpha rounded fills when `src_bg` is `None`.
#[allow(clippy::too_many_arguments)]
pub fn fill_frosted_rounded_rect(
    surf: &mut ShmSurface,
    src_bg: Option<&[u8]>,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    col: Rgb,
    alpha: f32,
) {
    let Some(bg) = src_bg else {
        fill_rounded_rect_alpha(surf, x, y, w, h, radius, col, alpha);
        return;
    };
    if bg.len() != surf.pixels().len() || w <= 0 || h <= 0 || alpha <= 0.001 {
        return;
    }
    let a = alpha.clamp(0.0, 1.0);
    let inv = 1.0 - a;
    let r = radius.clamp(0, (w.min(h) / 2).max(0));
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(sw);
    let y1 = (y + h).min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let rf = r as f32;
    let cx_l = x as f32 + rf;
    let cx_r = (x + w) as f32 - rf;
    let cy_t = y as f32 + rf;
    let cy_b = (y + h) as f32 - rf;
    let mid_a = (x + r).clamp(x0, x1);
    let mid_b = (x + w - r).clamp(mid_a, x1);
    let dst = surf.pixels_mut();

    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        let dy = if fy < cy_t {
            cy_t - fy
        } else if fy > cy_b {
            fy - cy_b
        } else {
            0.0
        };
        let row_off = (py as usize) * (sw as usize) * 4;
        if dy == 0.0 {
            for px in x0..x1 {
                let idx = row_off + (px as usize) * 4;
                dst[idx] = ((bg[idx] as f32) * inv + (col.2 as f32) * a).round() as u8;
                dst[idx + 1] = ((bg[idx + 1] as f32) * inv + (col.1 as f32) * a).round() as u8;
                dst[idx + 2] = ((bg[idx + 2] as f32) * inv + (col.0 as f32) * a).round() as u8;
                dst[idx + 3] = 255;
            }
            continue;
        }
        let paint_corner = |dst: &mut [u8], px: i32| {
            let fx = px as f32 + 0.5;
            let dx = if fx < cx_l { cx_l - fx } else { fx - cx_r };
            let cov = (rf + 0.5 - (dx * dx + dy * dy).sqrt()).clamp(0.0, 1.0);
            if cov > 0.001 {
                let idx = row_off + (px as usize) * 4;
                let tb = (bg[idx] as f32) * inv + (col.2 as f32) * a;
                let tg = (bg[idx + 1] as f32) * inv + (col.1 as f32) * a;
                let tr = (bg[idx + 2] as f32) * inv + (col.0 as f32) * a;
                if cov >= 0.999 {
                    dst[idx] = tb.round() as u8;
                    dst[idx + 1] = tg.round() as u8;
                    dst[idx + 2] = tr.round() as u8;
                } else {
                    let ci = 1.0 - cov;
                    dst[idx] = ((dst[idx] as f32) * ci + tb * cov).round() as u8;
                    dst[idx + 1] = ((dst[idx + 1] as f32) * ci + tg * cov).round() as u8;
                    dst[idx + 2] = ((dst[idx + 2] as f32) * ci + tr * cov).round() as u8;
                }
                dst[idx + 3] = 255;
            }
        };
        for px in x0..mid_a {
            paint_corner(dst, px);
        }
        for px in mid_a..mid_b {
            let idx = row_off + (px as usize) * 4;
            dst[idx] = ((bg[idx] as f32) * inv + (col.2 as f32) * a).round() as u8;
            dst[idx + 1] = ((bg[idx + 1] as f32) * inv + (col.1 as f32) * a).round() as u8;
            dst[idx + 2] = ((bg[idx + 2] as f32) * inv + (col.0 as f32) * a).round() as u8;
            dst[idx + 3] = 255;
        }
        for px in mid_b..x1 {
            paint_corner(dst, px);
        }
    }
}

/// Anti-aliased translucent rounded rectangle border stroke with uniform alpha (`0.0..=1.0`).
#[allow(clippy::too_many_arguments)]
pub fn stroke_rounded_rect_alpha(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    thickness: i32,
    col: Rgb,
    alpha: f32,
) {
    if w <= 0 || h <= 0 || thickness <= 0 || alpha <= 0.001 {
        return;
    }
    if alpha >= 0.999 {
        stroke_rounded_rect(surf, x, y, w, h, radius, thickness, col);
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(sw);
    let y1 = (y + h).min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let r = radius.clamp(0, (w.min(h) / 2).max(0));
    let t = thickness as f32;
    let rf = r as f32;
    let cx = x as f32 + (w as f32) * 0.5;
    let cy = y as f32 + (h as f32) * 0.5;
    let hx = (w as f32) * 0.5 - rf;
    let hy = (h as f32) * 0.5 - rf;
    let band = r.max(thickness) + 2;
    let mid_left = x + band;
    let mid_right = x + w - band;
    let mid_top = y + band;
    let mid_bot = y + h - band;
    let buf = surf.pixels_mut();

    for py in y0..y1 {
        let fy = (py as f32 + 0.5 - cy).abs();
        let row_off = (py as usize) * (sw as usize) * 4;
        let in_mid_y = py >= mid_top && py < mid_bot;
        for px in x0..x1 {
            if in_mid_y && px >= mid_left && px < mid_right {
                continue;
            }
            let fx = (px as f32 + 0.5 - cx).abs();
            let qx = (fx - hx).max(0.0);
            let qy = (fy - hy).max(0.0);
            let outside = (qx * qx + qy * qy).sqrt() + (fx - hx).max(fy - hy).min(0.0) - rf;
            let cov_outer = (0.5 - outside).clamp(0.0, 1.0);
            let cov_inner = (outside + t + 0.5).clamp(0.0, 1.0);
            let cov = (cov_outer * cov_inner * alpha).clamp(0.0, 1.0);
            if cov > 0.001 {
                blend_pixel(
                    buf,
                    row_off + (px as usize) * 4,
                    col,
                    (cov * 255.0).round() as u8,
                );
            }
        }
    }
}

/// Sample the brightest pixels inside `bg` over `(x, y, w, h)` composited under `tile_col @ alpha`
/// so text contrast checks work accurately even over bright frosted game scenes.
#[allow(clippy::too_many_arguments)]
pub fn region_bright_bg(
    bg: Option<&[u8]>,
    surf_w: u32,
    surf_h: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    tile_col: Rgb,
    alpha: f32,
) -> Rgb {
    let Some(raw) = bg else {
        return tile_col;
    };
    let sw = surf_w as i32;
    let sh = surf_h as i32;
    let needed = (surf_w as usize).saturating_mul(surf_h as usize).saturating_mul(4);
    if raw.len() < needed || w <= 0 || h <= 0 {
        return tile_col;
    }
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(sw);
    let y1 = (y + h).min(sh);
    let mut best_lum: u32 = 0;
    let mut best_rgb = (0u8, 0u8, 0u8);
    let step = 8usize;
    let mut py = y0;
    while py < y1 {
        let row = (py as usize) * (surf_w as usize) * 4;
        let mut px = x0;
        while px < x1 {
            let idx = row + (px as usize) * 4;
            let r = raw[idx + 2];
            let g = raw[idx + 1];
            let b = raw[idx];
            let lum = 299 * (r as u32) + 587 * (g as u32) + 114 * (b as u32);
            if lum >= best_lum {
                best_lum = lum;
                best_rgb = (r, g, b);
            }
            px += step as i32;
        }
        py += step as i32;
    }
    mix_rgb(best_rgb, tile_col, alpha.clamp(0.0, 1.0))
}

/// Anti-aliased filled circle.
pub fn fill_circle(surf: &mut ShmSurface, cx: f32, cy: f32, radius: f32, rgb: Rgb) {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = ((cx - radius - 1.5).floor() as i32).max(0);
    let y0 = ((cy - radius - 1.5).floor() as i32).max(0);
    let x1 = ((cx + radius + 1.5).ceil() as i32).min(sw);
    let y1 = ((cy + radius + 1.5).ceil() as i32).min(sh);
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let dy = (py as f32 + 0.5) - cy;
        let row = (py as usize) * stride;
        for px in x0..x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dist = (dx * dx + dy * dy).sqrt() - radius;
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(buf, (row + px as usize) * 4, rgb, (cov * 255.0).round() as u8);
            }
        }
    }
}

/// Anti-aliased thick line segment (used for live frametime graphs).
pub fn draw_line(
    surf: &mut ShmSurface,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    thickness: f32,
    rgb: Rgb,
) {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let half = (thickness * 0.5).max(0.5);
    let pad = half + 1.5;
    let bx0 = (x0.min(x1) - pad).floor().max(0.0) as i32;
    let by0 = (y0.min(y1) - pad).floor().max(0.0) as i32;
    let bx1 = (x0.max(x1) + pad).ceil().min(sw as f32) as i32;
    let by1 = (y0.max(y1) + pad).ceil().min(sh as f32) as i32;
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len2 = dx * dx + dy * dy;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in by0..by1 {
        let fy = py as f32 + 0.5;
        let row = (py as usize) * stride;
        for px in bx0..bx1 {
            let fx = px as f32 + 0.5;
            let t = if len2 > 1e-6 {
                (((fx - x0) * dx + (fy - y0) * dy) / len2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let proj_x = x0 + t * dx;
            let proj_y = y0 + t * dy;
            let dist = ((fx - proj_x).powi(2) + (fy - proj_y).powi(2)).sqrt() - half;
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(buf, (row + px as usize) * 4, rgb, (cov * 255.0).round() as u8);
            }
        }
    }
}

/// Draw text centered inside `[x, x + w]` x `[y, y + h]`, shrinking font size down to
/// `min_logical_px` and eliding on the right if a long translation would otherwise clip.
#[allow(clippy::too_many_arguments)]
pub fn draw_text_centered_fit(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    s: &str,
    logical_px: f32,
    min_logical_px: f32,
    scale: f32,
    role: FontRole,
    rgb: Rgb,
) {
    if w <= 2 || s.is_empty() {
        return;
    }
    let mut px = logical_px;
    let floor = min_logical_px.min(logical_px).max(6.5);
    let mut tw = text.measure_width(s, px, scale, role);
    while tw > w && px - 0.5 >= floor {
        px -= 0.5;
        tw = text.measure_width(s, px, scale, role);
    }
    let (asc, desc, _) = text.line_metrics(px, scale, role);
    let ty = y + (h - (asc + desc)) / 2 + asc;
    if tw <= w {
        let tx = x + ((w - tw) / 2).max(0);
        surf.draw_text(text, tx, ty, x + w, s, px, scale, role, rgb);
    } else {
        let fitted = text.elide_right(s, w, px, scale, role);
        let ftw = text.measure_width(&fitted, px, scale, role);
        let tx = x + ((w - ftw) / 2).max(0);
        surf.draw_text(text, tx, ty, x + w, &fitted, px, scale, role, rgb);
    }
}

/// Draw left-aligned text fitted within `[x, max_x]` via `elide_right` so long translations never
/// clip mid-glyph or spill onto neighbor controls.
#[allow(clippy::too_many_arguments)]
pub fn draw_text_fit(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    baseline_y: i32,
    max_x: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    rgb: Rgb,
) {
    let avail = (max_x - x).max(0);
    if avail <= 2 || s.is_empty() {
        return;
    }
    let tw = text.measure_width(s, logical_px, scale, role);
    if tw <= avail {
        surf.draw_text(text, x, baseline_y, max_x, s, logical_px, scale, role, rgb);
    } else {
        let fitted = text.elide_right(s, avail, logical_px, scale, role);
        surf.draw_text(text, x, baseline_y, max_x, &fitted, logical_px, scale, role, rgb);
    }
}

/// Draw text with a crisp 1-2px dark circular drop-outline for full readability
/// over bright or dark backgrounds in transparent mode.
#[allow(clippy::too_many_arguments)]
pub fn draw_text_outlined(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    baseline_y: i32,
    max_x: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    rgb: Rgb,
    outline: bool,
) {
    if outline {
        let d = if text.mode() == TextMode::Smooth {
            1
        } else {
            (scale * 0.75).round().max(1.0) as i32
        };
        let r2 = d * d + 1;
        let blk = (0, 0, 0);
        for oy in -d..=d {
            for ox in -d..=d {
                if (ox != 0 || oy != 0) && ox * ox + oy * oy <= r2 {
                    surf.draw_text(
                        text,
                        x + ox,
                        baseline_y + oy,
                        max_x + d,
                        s,
                        logical_px,
                        scale,
                        role,
                        blk,
                    );
                }
            }
        }
        if d >= 2 {
            surf.draw_text(
                text,
                x + 2,
                baseline_y + 2,
                max_x + 2,
                s,
                logical_px,
                scale,
                role,
                blk,
            );
        }
    }
    surf.draw_text(text, x, baseline_y, max_x, s, logical_px, scale, role, rgb);
}
