//! Fast anti-aliased rounded rectangles, pills, circles, and text helpers on `ShmSurface`.
//!
//! Uses `ShmSurface::fill_rect` for solid interior bands and only computes signed-distance
//! coverage on corner quadrants, keeping 4K @ 200% HiDPI redraws sub-millisecond.

use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

#[inline]
pub fn scale_px(v: i32, scale: f32) -> i32 {
    ((v as f32) * scale).round() as i32
}

#[inline]
pub fn mix_rgb(a: (u8, u8, u8), b: (u8, u8, u8), num: u32, den: u32) -> (u8, u8, u8) {
    let d = den.max(1);
    let n = num.min(d);
    let inv = d - n;
    (
        ((a.0 as u32 * inv + b.0 as u32 * n + d / 2) / d) as u8,
        ((a.1 as u32 * inv + b.1 as u32 * n + d / 2) / d) as u8,
        ((a.2 as u32 * inv + b.2 as u32 * n + d / 2) / d) as u8,
    )
}

#[inline]
fn blend_px_raw(buf: &mut [u8], bw: i32, bh: i32, x: i32, y: i32, rgb: (u8, u8, u8), alpha: u8) {
    if x < 0 || y < 0 || x >= bw || y >= bh || alpha == 0 {
        return;
    }
    let off = ((y as usize) * (bw as usize) + (x as usize)) * 4;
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

/// Fill an anti-aliased rounded rectangle.
pub fn fill_round_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    rgb: (u8, u8, u8),
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = radius.min(w / 2).min(h / 2).max(0);
    if r <= 0 {
        surf.fill_rect(x, y, w, h, rgb);
        return;
    }

    // Solid interior bands (fast memcpy fill)
    if h > 2 * r {
        surf.fill_rect(x, y + r, w, h - 2 * r, rgb);
    }
    if w > 2 * r {
        surf.fill_rect(x + r, y, w - 2 * r, r, rgb);
        surf.fill_rect(x + r, y + h - r, w - 2 * r, r, rgb);
    }

    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    let rf = r as f32;

    // 4 corner boxes: (box_x, box_y, center_x, center_y)
    let corners = [
        (x, y, x as f32 + rf, y as f32 + rf),
        (x + w - r, y, (x + w) as f32 - rf, y as f32 + rf),
        (x, y + h - r, x as f32 + rf, (y + h) as f32 - rf),
        (
            x + w - r,
            y + h - r,
            (x + w) as f32 - rf,
            (y + h) as f32 - rf,
        ),
    ];

    for (bx, by, cx, cy) in corners {
        for py in by..(by + r) {
            let dy = (py as f32 + 0.5) - cy;
            let dy2 = dy * dy;
            for px in bx..(bx + r) {
                let dx = (px as f32 + 0.5) - cx;
                let dist = (dx * dx + dy2).sqrt();
                let cov = (rf + 0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.01 {
                    let a = (cov * 255.0).round() as u8;
                    blend_px_raw(buf, bw, bh, px, py, rgb, a);
                }
            }
        }
    }
}

/// Stroke an anti-aliased rounded rectangle border.
#[allow(clippy::too_many_arguments)]
pub fn stroke_round_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    thickness: i32,
    rgb: (u8, u8, u8),
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let t = thickness.max(1);
    let r = radius.min(w / 2).min(h / 2).max(0);
    if r <= 0 {
        surf.stroke_rect(x, y, w, h, t, rgb);
        return;
    }

    // Straight edges
    if w > 2 * r {
        surf.fill_rect(x + r, y, w - 2 * r, t, rgb);
        surf.fill_rect(x + r, y + h - t, w - 2 * r, t, rgb);
    }
    if h > 2 * r {
        surf.fill_rect(x, y + r, t, h - 2 * r, rgb);
        surf.fill_rect(x + w - t, y + r, t, h - 2 * r, rgb);
    }

    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    let r_out = r as f32;
    let r_in = (r - t).max(0) as f32;
    let span = r.max(t);

    let corners = [
        (x, y, x as f32 + r_out, y as f32 + r_out),
        (x + w - span, y, (x + w) as f32 - r_out, y as f32 + r_out),
        (x, y + h - span, x as f32 + r_out, (y + h) as f32 - r_out),
        (
            x + w - span,
            y + h - span,
            (x + w) as f32 - r_out,
            (y + h) as f32 - r_out,
        ),
    ];

    for (bx, by, cx, cy) in corners {
        for py in by..(by + span) {
            let dy = (py as f32 + 0.5) - cy;
            let dy2 = dy * dy;
            for px in bx..(bx + span) {
                let dx = (px as f32 + 0.5) - cx;
                let dist = (dx * dx + dy2).sqrt();
                let outer = (r_out + 0.5 - dist).clamp(0.0, 1.0);
                let inner = if r_in > 0.0 {
                    (dist - (r_in - 0.5)).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                let cov = outer.min(inner);
                if cov > 0.01 {
                    let a = (cov * 255.0).round() as u8;
                    blend_px_raw(buf, bw, bh, px, py, rgb, a);
                }
            }
        }
    }
}

/// Fill an anti-aliased circle (e.g. crisp status dots).
pub fn fill_circle(surf: &mut ShmSurface, cx: f32, cy: f32, radius: f32, rgb: (u8, u8, u8)) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    let x0 = (cx - radius - 1.0).floor().max(0.0) as i32;
    let y0 = (cy - radius - 1.0).floor().max(0.0) as i32;
    let x1 = (cx + radius + 1.0).ceil().min(bw as f32) as i32;
    let y1 = (cy + radius + 1.0).ceil().min(bh as f32) as i32;
    for py in y0..y1 {
        let dy = (py as f32 + 0.5) - cy;
        let dy2 = dy * dy;
        for px in x0..x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dist = (dx * dx + dy2).sqrt();
            let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.01 {
                blend_px_raw(buf, bw, bh, px, py, rgb, (cov * 255.0).round() as u8);
            }
        }
    }
}

/// Draw single-line text clipped cleanly with `...` when exceeding `max_w`.
#[allow(clippy::too_many_arguments)]
pub fn draw_ellipsized(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    baseline_y: i32,
    max_w: i32,
    raw: &str,
    lpx: f32,
    scale: f32,
    role: FontRole,
    color: (u8, u8, u8),
) -> i32 {
    if max_w <= 4 || raw.is_empty() {
        return 0;
    }
    let full_w = text.measure_width(raw, lpx, scale, role);
    if full_w <= max_w {
        return surf.draw_text(text, x, baseline_y, x + max_w, raw, lpx, scale, role, color);
    }
    let ell = "...";
    let ell_w = text.measure_width(ell, lpx, scale, role);
    if ell_w >= max_w {
        return 0;
    }
    let target = max_w - ell_w;
    let chars: Vec<char> = raw.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let sub: String = chars[..mid].iter().collect();
        if text.measure_width(&sub, lpx, scale, role) <= target {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut out: String = chars[..lo].iter().collect();
    out.push_str(ell);
    surf.draw_text(text, x, baseline_y, x + max_w, &out, lpx, scale, role, color)
}

/// Word-wrap text into lines fitting within `max_w` physical pixels.
pub fn wrap_text(
    text: &mut TextEngine,
    raw: &str,
    max_w: i32,
    lpx: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    let mut out = Vec::new();
    for para in raw.split('\n') {
        if para.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if text.measure_width(&cand, lpx, scale, role) <= max_w {
                cur = cand;
                continue;
            }
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            // A single word wider than the line (a long unit / drop-in path) is split so it
            // never runs past the right edge; prefer breaking right after a '/'.
            let mut rest = word.to_string();
            while max_w > 0 && text.measure_width(&rest, lpx, scale, role) > max_w {
                let chars: Vec<(usize, char)> = rest.char_indices().collect();
                let mut fit = 0usize; // byte index where the fitting prefix ends
                for (i, (bi, ch)) in chars.iter().enumerate() {
                    let end = bi + ch.len_utf8();
                    if i > 0 && text.measure_width(&rest[..end], lpx, scale, role) > max_w {
                        break;
                    }
                    fit = end;
                }
                let cut = rest[..fit]
                    .rfind('/')
                    .map(|p| p + 1)
                    .filter(|&p| p >= fit / 2 && p < rest.len())
                    .unwrap_or(fit);
                if cut == 0 || cut >= rest.len() {
                    break;
                }
                out.push(rest[..cut].to_string());
                rest = rest[cut..].to_string();
            }
            cur = rest;
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    out
}

/// Keep at most `max` wrapped lines; anything past them is folded into the last kept line so
/// an ellipsizing draw shows "…" instead of silently dropping the overflow.
pub fn clamp_lines(mut lines: Vec<String>, max: usize) -> Vec<String> {
    if max == 0 {
        return Vec::new();
    }
    if lines.len() > max {
        let rest: Vec<String> = lines.split_off(max);
        let last = lines.last_mut().expect("max > 0");
        for piece in rest {
            if !(last.ends_with('/') || last.is_empty()) {
                last.push(' ');
            }
            last.push_str(&piece);
        }
    }
    lines
}

/// Pixel rows `[y, y + h)` × columns `[x, x + w)` saved from a surface, so content drawn
/// past a viewport edge can be wiped by restoring them (the surface has no clip rect).
pub struct PixelBand {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    data: Vec<u8>,
}

pub fn save_band(surf: &ShmSurface, x: i32, y: i32, w: i32, h: i32) -> Option<PixelBand> {
    let (bw, bh) = (surf.width() as i32, surf.height() as i32);
    let (x0, y0) = (x.clamp(0, bw), y.clamp(0, bh));
    let (x1, y1) = ((x + w).clamp(0, bw), (y + h).clamp(0, bh));
    if x0 >= x1 || y0 >= y1 {
        return None;
    }
    let (x, y, w, h) = (x0 as usize, y0 as usize, (x1 - x0) as usize, (y1 - y0) as usize);
    let stride = bw as usize * 4;
    let px = surf.pixels();
    if px.len() < (y + h) * stride {
        return None;
    }
    let mut data = Vec::with_capacity(w * h * 4);
    for row in y..y + h {
        let off = row * stride + x * 4;
        data.extend_from_slice(&px[off..off + w * 4]);
    }
    Some(PixelBand { x, y, w, h, data })
}

pub fn restore_band(surf: &mut ShmSurface, band: &PixelBand) {
    let stride = surf.width() as usize * 4;
    let px = surf.pixels_mut();
    if px.len() < (band.y + band.h) * stride {
        return;
    }
    let rb = band.w * 4;
    for i in 0..band.h {
        let off = (band.y + i) * stride + band.x * 4;
        px[off..off + rb].copy_from_slice(&band.data[i * rb..(i + 1) * rb]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_word_is_split_to_fit_and_prefers_slash_breaks() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let path = "/tmp/some/very/long/home/folder/.config/systemd/user/example-agent.service.d/90-nfua-services.conf";
        let note = format!("Apply writes these settings to {path} (a drop-in).");
        let max_w = 260;
        let lines = wrap_text(&mut text, &note, max_w, 11.0, 1.0, FontRole::UiRegular);
        assert!(lines.len() > 2);
        for l in &lines {
            assert!(
                text.measure_width(l, 11.0, 1.0, FontRole::UiRegular) <= max_w,
                "line wider than the box: {l:?}"
            );
        }
        // Nothing is lost: joining the path pieces gives the path back.
        let joined: String = lines.concat();
        assert!(joined.replace(' ', "").contains(&path.replace(' ', "")));
        // Path pieces break right after a '/' where possible.
        assert!(lines.iter().filter(|l| l.contains('/')).any(|l| l.ends_with('/')));
        // Folding the overflow keeps the full text on the last line (for "…").
        let two = clamp_lines(lines.clone(), 2);
        assert_eq!(two.len(), 2);
        assert!(two[1].len() > lines[1].len());
        assert!(two[1].ends_with("(a drop-in)."));
        assert_eq!(clamp_lines(vec!["a".into()], 2), ["a"]);
        assert!(clamp_lines(vec!["a".into()], 0).is_empty());
        // Short text is unchanged.
        assert_eq!(
            wrap_text(&mut text, "two words", 400, 11.0, 1.0, FontRole::UiRegular),
            ["two words"]
        );
    }

    #[test]
    fn band_save_restore_round_trips_and_clamps() {
        let mut surf = ShmSurface::new_offscreen(40, 30);
        surf.fill_rect(0, 0, 40, 30, (10, 20, 30));
        let band = save_band(&surf, 5, -4, 20, 10).expect("band inside surface");
        surf.fill_rect(0, 0, 40, 30, (200, 0, 0));
        restore_band(&mut surf, &band);
        let px = surf.pixels();
        let at = |x: usize, y: usize| &px[(y * 40 + x) * 4..(y * 40 + x) * 4 + 3];
        assert_eq!(at(5, 0), [30, 20, 10]); // BGR(A)
        assert_eq!(at(24, 5), [30, 20, 10]);
        assert_eq!(at(25, 5), [0, 0, 200]); // outside the band: untouched
        assert_eq!(at(5, 6), [0, 0, 200]);
        assert!(save_band(&surf, 50, 0, 10, 10).is_none());
    }
}
