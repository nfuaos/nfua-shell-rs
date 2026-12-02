//! Anti-aliased 2D drawing primitives on `ShmSurface` BGRA32 buffers for crisp HiDPI UI,
//! layered cleanly atop `nfua_common_rs::modern_ui`.

use nfua_common_rs::modern_ui::{
    fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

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
    buf[idx] = ((rgb.2 as u32 * a + buf[idx] as u32 * inv + 127) / 255) as u8;
    buf[idx + 1] = ((rgb.1 as u32 * a + buf[idx + 1] as u32 * inv + 127) / 255) as u8;
    buf[idx + 2] = ((rgb.0 as u32 * a + buf[idx + 2] as u32 * inv + 127) / 255) as u8;
    buf[idx + 3] = 255;
}

/// Draw a C6 Titanium Neon elevated armor card with custom fill, border, and crisp 12% top
/// specular highlight in dark mode.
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
    specular_top: bool,
    is_light: bool,
) {
    let bw = border_w.max(1);
    fill_rounded_rect(surf, x, y, w, h, radius, bg);
    stroke_rounded_rect(surf, x, y, w, h, radius, bw, border);
    if !is_light && specular_top && w > radius * 2 + 4 {
        let spec = mix_rgb(bg, (255, 255, 255), 0.12);
        surf.fill_rect(x + radius, y + bw, w - radius * 2, bw.min(2), spec);
    }
}

/// Draw a Code C full-pill badge with optional live indicator dot and centered label.
/// Returns the rendered badge width in physical pixels.
#[allow(clippy::too_many_arguments)]
pub fn draw_pill_badge(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    h: i32,
    bg: Rgb,
    border: Rgb,
    fg: Rgb,
    dot_col: Option<Rgb>,
    label: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    spaced: bool,
) -> i32 {
    let s = |v: f32| (v * scale).round() as i32;
    let bw = s(1.0).max(1);
    let sp_extra = s(0.7).max(1);
    let tw = if spaced {
        measure_spaced(text, label, logical_px, scale, role, sp_extra)
    } else {
        text.measure_width(label, logical_px, scale, role)
    };
    let dot_d = if dot_col.is_some() { s(6.0).max(4) } else { 0 };
    let dot_gap = if dot_col.is_some() { s(5.0) } else { 0 };
    let pad_x = s(9.0);
    let w = pad_x * 2 + dot_d + dot_gap + tw;
    let r = h / 2;
    fill_rounded_rect(surf, x, y, w, h, r, bg);
    stroke_rounded_rect(surf, x, y, w, h, r, bw, border);

    let mut cx = x + pad_x;
    if let Some(dc) = dot_col {
        let dr = (dot_d as f32) * 0.5;
        fill_circle(surf, cx as f32 + dr, y as f32 + (h as f32) * 0.5, dr, dc);
        cx += dot_d + dot_gap;
    }
    let (a, d, _) = text.line_metrics(logical_px, scale, role);
    let base_y = y + (h - (a + d)) / 2 + a;
    if spaced {
        draw_text_spaced(surf, text, cx, base_y, x + w - pad_x + 2, label, logical_px, scale, role, sp_extra, fg);
    } else {
        surf.draw_text(text, cx, base_y, x + w - pad_x + 2, label, logical_px, scale, role, fg);
    }
    w
}

/// Draw a Code C visual full-pill slider with accent fill and tactile thumb knob.
#[allow(clippy::too_many_arguments)]
pub fn draw_pill_slider(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    frac: f32,
    enabled: bool,
    hovered: bool,
    focused: bool,
    tok: &ModernTokens,
    scale: f32,
) {
    let s = |v: f32| (v * scale).round() as i32;
    let bw = s(1.0).max(1);
    let f = frac.clamp(0.0, 1.0);
    let track_h = s(6.0).max(4);
    let knob_d = s(14.0).max(10).min(h - s(2.0).max(2));
    let knob_r = knob_d / 2;
    let ty = y + (h - track_h) / 2;
    let tx = x + knob_r;
    let tw = (w - knob_d).max(s(12.0));
    let track_r = track_h / 2;

    // Inactive pill track
    fill_rounded_rect(surf, tx, ty, tw, track_h, track_r, tok.card2);
    stroke_rounded_rect(surf, tx, ty, tw, track_h, track_r, bw, tok.border);

    // Active filled portion
    let fill_col = if enabled {
        tok.accent
    } else {
        mix_rgb(tok.card2, tok.muted, 0.45)
    };
    let fill_w = ((tw as f32) * f).round() as i32;
    if fill_w > 0 {
        fill_rounded_rect(surf, tx, ty, fill_w.max(track_h).min(tw), track_h, track_r, fill_col);
    }

    // Tactile pill knob
    let kx = tx + fill_w - knob_r;
    let ky = y + (h - knob_d) / 2;
    let knob_bg = if enabled {
        (255, 255, 255)
    } else {
        mix_rgb(tok.card2, tok.muted, 0.65)
    };
    let knob_bdr = if focused || hovered {
        tok.accent
    } else if enabled {
        tok.border_strong
    } else {
        tok.border
    };
    let kbw = if focused || hovered { s(2.0).max(2) } else { bw };
    fill_rounded_rect(surf, kx, ky, knob_d, knob_d, knob_r, knob_bg);
    stroke_rounded_rect(surf, kx, ky, knob_d, knob_d, knob_r, kbw, knob_bdr);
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

/// Measure uppercase letter-spaced label width.
pub fn measure_spaced(
    text: &mut TextEngine,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    extra_px: i32,
) -> i32 {
    let chars: Vec<char> = s.chars().collect();
    if chars.is_empty() {
        return 0;
    }
    let mut total = 0;
    let mut buf = [0u8; 4];
    for (i, ch) in chars.iter().enumerate() {
        let slice = ch.encode_utf8(&mut buf);
        total += text.measure_width(slice, logical_px, scale, role);
        if i + 1 < chars.len() {
            total += extra_px;
        }
    }
    total
}

/// Draw letter-spaced text (used for `STANDBY`, `REPLAY`, `GPU` badge headings).
#[allow(clippy::too_many_arguments)]
pub fn draw_text_spaced(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    mut x: i32,
    baseline_y: i32,
    max_x: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    extra_px: i32,
    rgb: Rgb,
) {
    let mut buf = [0u8; 4];
    for ch in s.chars() {
        if x >= max_x {
            break;
        }
        let slice = ch.encode_utf8(&mut buf);
        surf.draw_text(text, x, baseline_y, max_x, slice, logical_px, scale, role, rgb);
        x += text.measure_width(slice, logical_px, scale, role) + extra_px;
    }
}

/// Draw text centered horizontally inside `[x, x + w]` and vertically inside `[y, y + h]`.
#[allow(clippy::too_many_arguments)]
pub fn draw_text_centered(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    rgb: Rgb,
) {
    let tw = text.measure_width(s, logical_px, scale, role);
    let (asc, desc, _) = text.line_metrics(logical_px, scale, role);
    let tx = x + ((w - tw) / 2).max(0);
    let ty = y + (h - (asc + desc)) / 2 + asc;
    surf.draw_text(text, tx, ty, x + w, s, logical_px, scale, role, rgb);
}

/// Draw text with a crisp 1px dark outline (matching MangoHud `text_outline`).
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
        let d = (scale * 0.75).round().max(1.0) as i32;
        let blk = (0, 0, 0);
        for (ox, oy) in [(-d, 0), (d, 0), (0, -d), (0, d)] {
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
    surf.draw_text(text, x, baseline_y, max_x, s, logical_px, scale, role, rgb);
}
