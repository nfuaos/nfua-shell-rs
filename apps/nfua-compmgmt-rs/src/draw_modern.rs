//! Crisp anti-aliased modern UI drawing primitives on `ShmSurface` (BGRA32).

use nfua_common_rs::shm_surface::ShmSurface;

use crate::theme_mmc::Rgb;

#[inline]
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

/// Fill an anti-aliased rounded rectangle.
pub fn fill_rounded_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    rgb: Rgb,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = radius.max(0).min(w / 2).min(h / 2);
    if r <= 0 {
        surf.fill_rect(x, y, w, h, rgb);
        return;
    }

    // Fast solid fills for interior bands
    surf.fill_rect(x + r, y, w - 2 * r, h, rgb);
    surf.fill_rect(x, y + r, r, h - 2 * r, rgb);
    surf.fill_rect(x + w - r, y + r, r, h - 2 * r, rgb);

    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let rf = r as f32;

    let corners = [
        (x, y, (x + r) as f32, (y + r) as f32),
        (x + w - r, y, (x + w - r) as f32, (y + r) as f32),
        (x, y + h - r, (x + r) as f32, (y + h - r) as f32),
        (x + w - r, y + h - r, (x + w - r) as f32, (y + h - r) as f32),
    ];
    for (bx, by, cx, cy) in corners {
        for py in by..(by + r) {
            for px in bx..(bx + r) {
                let dx = (px as f32 + 0.5) - cx;
                let dy = (py as f32 + 0.5) - cy;
                let dist = (dx * dx + dy * dy).sqrt();
                let cov = (rf - dist + 0.5).clamp(0.0, 1.0);
                if cov > 0.004 {
                    blend_px(buf, stride, bw, bh, px, py, rgb, cov);
                }
            }
        }
    }
}

/// Stroke an anti-aliased rounded rectangle hairline border.
#[allow(clippy::too_many_arguments)]
pub fn stroke_rounded_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    thickness: i32,
    rgb: Rgb,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let t = thickness.max(1);
    let r = radius.max(0).min(w / 2).min(h / 2);
    if r <= 0 {
        surf.stroke_rect(x, y, w, h, t, rgb);
        return;
    }

    // Straight edges
    surf.fill_rect(x + r, y, w - 2 * r, t, rgb);
    surf.fill_rect(x + r, y + h - t, w - 2 * r, t, rgb);
    surf.fill_rect(x, y + r, t, h - 2 * r, rgb);
    surf.fill_rect(x + w - t, y + r, t, h - 2 * r, rgb);

    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let r_out = r as f32;
    let r_in = (r - t).max(0) as f32;

    let corners = [
        (x, y, (x + r) as f32, (y + r) as f32),
        (x + w - r, y, (x + w - r) as f32, (y + r) as f32),
        (x, y + h - r, (x + r) as f32, (y + h - r) as f32),
        (x + w - r, y + h - r, (x + w - r) as f32, (y + h - r) as f32),
    ];
    for (bx, by, cx, cy) in corners {
        for py in by..(by + r) {
            for px in bx..(bx + r) {
                let dx = (px as f32 + 0.5) - cx;
                let dy = (py as f32 + 0.5) - cy;
                let dist = (dx * dx + dy * dy).sqrt();
                let outer = (r_out - dist + 0.5).clamp(0.0, 1.0);
                let inner = (dist - r_in + 0.5).clamp(0.0, 1.0);
                let cov = outer.min(inner);
                if cov > 0.004 {
                    blend_px(buf, stride, bw, bh, px, py, rgb, cov);
                }
            }
        }
    }
}

/// Fill and hairline-stroke a rounded card.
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
    fill_rounded_rect(surf, x, y, w, h, radius, fill);
    stroke_rounded_rect(surf, x, y, w, h, radius, stroke_w, border);
}

/// Fill a rounded pill with optional 1px border.
#[allow(clippy::too_many_arguments)]
pub fn draw_pill(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    fill: Rgb,
    border: Option<(Rgb, i32)>,
) {
    let r = (h / 2).max(1);
    fill_rounded_rect(surf, x, y, w, h, r, fill);
    if let Some((bcol, sw)) = border {
        stroke_rounded_rect(surf, x, y, w, h, r, sw, bcol);
    }
}

/// Draw a sleek rounded progress bar (`pct` in `0.0..=100.0`).
#[allow(clippy::too_many_arguments)]
pub fn draw_progress_bar(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    pct: f64,
    track: Rgb,
    fill: Rgb,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = (h / 2).max(1);
    fill_rounded_rect(surf, x, y, w, h, r, track);
    let clamped = pct.clamp(0.0, 100.0);
    if clamped > 0.2 {
        let fw = ((w as f64) * (clamped / 100.0)).round() as i32;
        let fw = fw.clamp(h.min(w), w);
        fill_rounded_rect(surf, x, y, fw, h, r, fill);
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
