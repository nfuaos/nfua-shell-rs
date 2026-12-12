//! Crisp anti-aliased modern/classic UI drawing primitives on `ShmSurface` (BGRA32).
//!
//! Delegates rounded rectangle fill & stroke to `nfua_common_rs::modern_ui` so `Modern`
//! (rounded) and `Classic` (`radius == 0` sharp) share exact SIMD SDF geometry.

use nfua_common_rs::modern_ui;
use nfua_common_rs::shm_surface::ShmSurface;

use crate::theme_mmc::Rgb;

pub use nfua_common_rs::modern_ui::{fill_rounded_rect, stroke_rounded_rect};

#[inline]
#[allow(clippy::too_many_arguments)]
fn blend_px(buf: &mut [u8], stride: usize, bw: i32, bh: i32, x: i32, y: i32, rgb: Rgb, alpha: f32) {
    if x < 0 || y < 0 || x >= bw || y >= bh || alpha <= 0.004 {
        return;
    }
    let idx = (y as usize * stride + x as usize) * 4;
    if alpha >= 0.996 {
        buf[idx] = rgb.2;
        buf[idx + 1] = rgb.1;
        buf[idx + 2] = rgb.0;
        buf[idx + 3] = 255;
        return;
    }
    let a = alpha.clamp(0.0, 1.0);
    let inv = 1.0 - a;
    buf[idx] = (rgb.2 as f32 * a + buf[idx] as f32 * inv).round() as u8;
    buf[idx + 1] = (rgb.1 as f32 * a + buf[idx + 1] as f32 * inv).round() as u8;
    buf[idx + 2] = (rgb.0 as f32 * a + buf[idx + 2] as f32 * inv).round() as u8;
    buf[idx + 3] = 255;
}

/// Fill and hairline-stroke a card with explicit corner radius (`0` = Classic sharp).
#[allow(clippy::too_many_arguments)]
pub fn draw_card(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    fill: Rgb,
    border: Rgb,
    stroke_w: i32,
) {
    draw_card_specular(surf, x, y, w, h, radius, fill, border, stroke_w, false);
}

#[allow(clippy::too_many_arguments)]
pub fn draw_card_specular(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    fill: Rgb,
    border: Rgb,
    stroke_w: i32,
    _specular: bool,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = radius.max(0).min(w / 2).min(h / 2);
    let bw = stroke_w.max(1);
    fill_rounded_rect(surf, x, y, w, h, r, fill);
    stroke_rounded_rect(surf, x, y, w, h, r, bw, border);
}

/// Fill a pill or sharp badge with explicit corner radius (`0` = Classic sharp) and optional border.
#[allow(clippy::too_many_arguments)]
pub fn draw_pill(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    fill: Rgb,
    border: Option<(Rgb, i32)>,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = radius.max(0).min(w / 2).min(h / 2);
    fill_rounded_rect(surf, x, y, w, h, r, fill);
    if let Some((bcol, sw)) = border {
        stroke_rounded_rect(surf, x, y, w, h, r, sw.max(1), bcol);
    }
}

/// Draw a sleek progress bar (`pct` in `0.0..=100.0`) with explicit radius (`0` = Classic sharp).
#[allow(clippy::too_many_arguments)]
pub fn draw_progress_bar(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    pct: f64,
    track: Rgb,
    fill: Rgb,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = radius.max(0).min(w / 2).min(h / 2);
    fill_rounded_rect(surf, x, y, w, h, r, track);
    let clamped = pct.clamp(0.0, 100.0);
    if clamped > 0.2 {
        let fw = ((w as f64) * (clamped / 100.0)).round() as i32;
        let fw = fw.clamp(h.min(w), w);
        fill_rounded_rect(surf, x, y, fw, h, r, fill);
    }
}

/// Draw a small anti-aliased solid circle dot, or crisp square dot when `sharp` is true.
pub fn draw_dot_styled(surf: &mut ShmSurface, cx: i32, cy: i32, radius: f32, rgb: Rgb, sharp: bool) {
    if sharp {
        let sz = (radius * 2.0).round().max(2.0) as i32;
        modern_ui::fill_rounded_rect(surf, cx - sz / 2, cy - sz / 2, sz, sz, 0, rgb);
    } else {
        draw_dot(surf, cx, cy, radius, rgb);
    }
}

/// Draw a small anti-aliased solid circle dot.
pub fn draw_dot(surf: &mut ShmSurface, cx: i32, cy: i32, radius: f32, rgb: Rgb) {
    let r_ceil = radius.ceil() as i32 + 1;
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in (cy - r_ceil)..=(cy + r_ceil) {
        for px in (cx - r_ceil)..=(cx + r_ceil) {
            let dx = (px - cx) as f32;
            let dy = (py - cy) as f32;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (radius - dist + 0.5).clamp(0.0, 1.0);
            if cov > 0.004 {
                blend_px(buf, stride, bw, bh, px, py, rgb, cov);
            }
        }
    }
}

/// Draw a crisp 3-dot horizontal overflow indicator (`⋯`).
pub fn draw_more_dots(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, rgb: Rgb) {
    let step = (4.5 * scale).round() as i32;
    let r = (1.35 * scale).max(1.0);
    draw_dot(surf, cx - step, cy, r, rgb);
    draw_dot(surf, cx, cy, r, rgb);
    draw_dot(surf, cx + step, cy, r, rgb);
}

/// Draw a lightweight telemetry sparkline inside `(x, y, w, h)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_sparkline(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    values: &[f64],
    max_val: f64,
    line_rgb: Rgb,
    fill_alpha: f32,
    stroke_px: i32,
) {
    if w < 8 || h < 6 || values.len() < 2 {
        return;
    }
    let max_v = max_val.max(1.0);
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let n = values.len();

    let mut prev_y: Option<i32> = None;
    for col in 0..w {
        let t = (col as f64) * ((n - 1) as f64) / ((w - 1).max(1) as f64);
        let i0 = (t.floor() as usize).min(n - 1);
        let i1 = (i0 + 1).min(n - 1);
        let frac = t - (i0 as f64);
        let v = values[i0] * (1.0 - frac) + values[i1] * frac;
        let norm = (v / max_v).clamp(0.0, 1.0);
        let py = y + h - 1 - ((norm * ((h - 2).max(1) as f64)).round() as i32);

        // Soft fill under line
        for fy in (py + 1)..(y + h) {
            blend_px(buf, stride, bw, bh, x + col, fy, line_rgb, fill_alpha);
        }

        // Connect consecutive columns vertically for a continuous line
        let (y_lo, y_hi) = if let Some(p) = prev_y {
            (p.min(py), p.max(py))
        } else {
            (py, py)
        };
        let half = (stroke_px - 1).max(0);
        for ly in (y_lo - half)..=(y_hi + half) {
            if ly >= y && ly < y + h {
                blend_px(buf, stride, bw, bh, x + col, ly, line_rgb, 1.0);
            }
        }
        prev_y = Some(py);
    }
}
