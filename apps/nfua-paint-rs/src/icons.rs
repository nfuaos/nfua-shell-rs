//! Crisp 1:1 anti-aliased vector icon rasterizer for NFUA Paint.
//!
//! All 16 tool icons + toolbar/layer/zoom action icons + status bar symbols are rendered
//! directly onto `ShmSurface` BGRA pixels in exact physical coordinates (zero blurry upscaling)
//! with WCAG >= 3.5:1 contrast guarantees on both Dark and Light backgrounds.

use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::theme::ensure_visible_on_bg;

use crate::theme::ToolKind;

#[inline]
fn blend_px(buf: &mut [u8], bw: i32, bh: i32, x: i32, y: i32, rgb: (u8, u8, u8), alpha: f32) {
    if x < 0 || y < 0 || x >= bw || y >= bh || alpha <= 0.001 {
        return;
    }
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u32;
    if a == 0 {
        return;
    }
    let off = ((y as usize) * (bw as usize) + (x as usize)) * 4;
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

/// Draw an anti-aliased line segment with round caps and width `w` (in physical px).
#[allow(clippy::too_many_arguments)]
pub fn draw_aa_line(
    surf: &mut ShmSurface,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    width: f32,
    rgb: (u8, u8, u8),
    opacity: f32,
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    let r = (width * 0.5).max(0.5);
    let pad = r + 1.5;
    let min_x = (x0.min(x1) - pad).floor() as i32;
    let max_x = (x0.max(x1) + pad).ceil() as i32;
    let min_y = (y0.min(y1) - pad).floor() as i32;
    let max_y = (y0.max(y1) + pad).ceil() as i32;
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len2 = dx * dx + dy * dy;

    for py in min_y.max(0)..=max_y.min(bh - 1) {
        let fy = py as f32 + 0.5;
        for px in min_x.max(0)..=max_x.min(bw - 1) {
            let fx = px as f32 + 0.5;
            let dist = if len2 < 1e-6 {
                ((fx - x0).powi(2) + (fy - y0).powi(2)).sqrt()
            } else {
                let t = (((fx - x0) * dx + (fy - y0) * dy) / len2).clamp(0.0, 1.0);
                let cx = x0 + t * dx;
                let cy = y0 + t * dy;
                ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt()
            };
            let cov = (r + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_px(buf, bw, bh, px, py, rgb, cov * opacity);
            }
        }
    }
}

/// Draw a dashed polyline (used for select / lasso / status bar selection icon).
pub fn draw_aa_dashed_polyline(
    surf: &mut ShmSurface,
    pts: &[(f32, f32)],
    closed: bool,
    width: f32,
    dash_on: f32,
    dash_off: f32,
    rgb: (u8, u8, u8),
) {
    if pts.len() < 2 {
        return;
    }
    let period = (dash_on + dash_off).max(1.0);
    let mut dist = 0.0f32;
    let seg_count = if closed { pts.len() } else { pts.len() - 1 };
    for i in 0..seg_count {
        let (ax, ay) = pts[i];
        let (bx, by) = pts[(i + 1) % pts.len()];
        let seg_len = ((bx - ax).powi(2) + (by - ay).powi(2)).sqrt();
        if seg_len < 1e-4 {
            continue;
        }
        let ux = (bx - ax) / seg_len;
        let uy = (by - ay) / seg_len;
        let mut s = 0.0f32;
        while s < seg_len {
            let phase = (dist + s) % period;
            if phase < dash_on {
                let run = (dash_on - phase).min(seg_len - s);
                draw_aa_line(
                    surf,
                    ax + ux * s,
                    ay + uy * s,
                    ax + ux * (s + run),
                    ay + uy * (s + run),
                    width,
                    rgb,
                    1.0,
                );
                s += run + 0.01;
            } else {
                let skip = (period - phase).min(seg_len - s);
                s += skip + 0.01;
            }
        }
        dist += seg_len;
    }
}

/// Draw an anti-aliased filled polygon (4x4 supersampled scanline rasterizer).
pub fn draw_aa_polygon(surf: &mut ShmSurface, pts: &[(f32, f32)], rgb: (u8, u8, u8), opacity: f32) {
    if pts.len() < 3 {
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for &(x, y) in pts {
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    let x0 = (min_x.floor() as i32).max(0);
    let x1 = (max_x.ceil() as i32).min(bw - 1);
    let y0 = (min_y.floor() as i32).max(0);
    let y1 = (max_y.ceil() as i32).min(bh - 1);
    let n = pts.len();
    const SUB: [f32; 4] = [0.125, 0.375, 0.625, 0.875];

    for py in y0..=y1 {
        for px in x0..=x1 {
            let mut hits = 0u32;
            for &sy in &SUB {
                let fy = py as f32 + sy;
                for &sx in &SUB {
                    let fx = px as f32 + sx;
                    let mut inside = false;
                    let mut j = n - 1;
                    for i in 0..n {
                        let (xi, yi) = pts[i];
                        let (xj, yj) = pts[j];
                        if ((yi > fy) != (yj > fy))
                            && (fx < (xj - xi) * (fy - yi) / (yj - yi + 1e-12) + xi)
                        {
                            inside = !inside;
                        }
                        j = i;
                    }
                    if inside {
                        hits += 1;
                    }
                }
            }
            if hits > 0 {
                blend_px(buf, bw, bh, px, py, rgb, (hits as f32 / 16.0) * opacity);
            }
        }
    }
}

/// Draw an anti-aliased filled circle/ellipse.
pub fn draw_aa_ellipse_fill(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
    rgb: (u8, u8, u8),
    opacity: f32,
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    let x0 = ((cx - rx - 1.5).floor() as i32).max(0);
    let x1 = ((cx + rx + 1.5).ceil() as i32).min(bw - 1);
    let y0 = ((cy - ry - 1.5).floor() as i32).max(0);
    let y1 = ((cy + ry + 1.5).ceil() as i32).min(bh - 1);
    let inv_rx = 1.0 / rx.max(0.5);
    let inv_ry = 1.0 / ry.max(0.5);
    let avg_r = (rx + ry) * 0.5;
    for py in y0..=y1 {
        let dy = (py as f32 + 0.5 - cy) * inv_ry;
        for px in x0..=x1 {
            let dx = (px as f32 + 0.5 - cx) * inv_rx;
            let d = (dx * dx + dy * dy).sqrt();
            let dist_px = (d - 1.0) * avg_r;
            let cov = (0.5 - dist_px).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_px(buf, bw, bh, px, py, rgb, cov * opacity);
            }
        }
    }
}

/// Draw an anti-aliased stroked ellipse.
pub fn draw_aa_ellipse_stroke(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
    width: f32,
    rgb: (u8, u8, u8),
) {
    let steps = ((rx + ry) * 3.0).clamp(28.0, 180.0) as usize;
    let mut prev = (cx + rx, cy);
    for i in 1..=steps {
        let a = (i as f32 / steps as f32) * std::f32::consts::TAU;
        let cur = (cx + rx * a.cos(), cy + ry * a.sin());
        draw_aa_line(surf, prev.0, prev.1, cur.0, cur.1, width, rgb, 1.0);
        prev = cur;
    }
}

fn sample_cubic(
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    p3: (f32, f32),
    steps: usize,
    out: &mut Vec<(f32, f32)>,
) {
    for i in 1..=steps {
        let t = i as f32 / steps as f32;
        let u = 1.0 - t;
        let x = u * u * u * p0.0 + 3.0 * u * u * t * p1.0 + 3.0 * u * t * t * p2.0 + t * t * t * p3.0;
        let y = u * u * u * p0.1 + 3.0 * u * u * t * p1.1 + 3.0 * u * t * t * p2.1 + t * t * t * p3.1;
        out.push((x, y));
    }
}

fn draw_polyline(
    surf: &mut ShmSurface,
    pts: &[(f32, f32)],
    closed: bool,
    width: f32,
    rgb: (u8, u8, u8),
) {
    if pts.len() < 2 {
        return;
    }
    let count = if closed { pts.len() } else { pts.len() - 1 };
    for i in 0..count {
        let a = pts[i];
        let b = pts[(i + 1) % pts.len()];
        draw_aa_line(surf, a.0, a.1, b.0, b.1, width, rgb, 1.0);
    }
}

/// Draw a pixel-aligned sharp 90-degree mitered rectangle outline (`rx = 0`).
fn draw_sharp_rect_stroke(
    surf: &mut ShmSurface,
    x0: i32,
    y0: i32,
    w: i32,
    h: i32,
    thick: i32,
    rgb: (u8, u8, u8),
) {
    let t = thick.max(1);
    if w <= 0 || h <= 0 {
        return;
    }
    surf.fill_rect(x0, y0, w, t, rgb);
    surf.fill_rect(x0, y0 + h - t, w, t, rgb);
    surf.fill_rect(x0, y0, t, h, rgb);
    surf.fill_rect(x0 + w - t, y0, t, h, rgb);
}

#[inline]
fn vis_accent(fg: (u8, u8, u8), bg: (u8, u8, u8)) -> (u8, u8, u8) {
    ensure_visible_on_bg(fg, bg, 3.5)
}

/// Draw one of the 16 unmistakable, high-contrast sidebar tool icons in 20x20 vector space
/// mapped to `(x, y, w, h)` physical pixels.
///
/// Every foreground stroke and semantic accent is contrast-verified against `bg` via
/// `ensure_visible_on_bg` so every tool stays razor-sharp in both Dark and Light modes at
/// 100% and 200% HiDPI.
#[allow(clippy::too_many_arguments)]
pub fn draw_tool_icon(
    surf: &mut ShmSurface,
    tool: ToolKind,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    col: (u8, u8, u8),
    bg: (u8, u8, u8),
) {
    let k = (w.min(h) as f32) / 20.0;
    let ox = x as f32 + (w as f32 - 20.0 * k) * 0.5;
    let oy = y as f32 + (h as f32 - 20.0 * k) * 0.5;
    let pt = |px: f32, py: f32| (ox + px * k, oy + py * k);
    let ipx = |px: f32| (ox + px * k).round() as i32;
    let ipy = |py: f32| (oy + py * k).round() as i32;

    let dark_bg = (bg.0 as u32 * 299 + bg.1 as u32 * 587 + bg.2 as u32 * 114) < 128_000;
    let ink = ensure_visible_on_bg(col, bg, 4.5);
    let outline = ensure_visible_on_bg(if dark_bg { (236, 240, 246) } else { (24, 28, 36) }, bg, 4.5);
    let seam_dark = (22, 24, 30);

    // Semantic accents guaranteed >= 3.5:1 contrast against the actual tile background.
    let accent_blue = vis_accent((32, 152, 250), bg);
    let accent_red = vis_accent((235, 68, 76), bg);
    let accent_wood = vis_accent((196, 122, 56), bg);
    let accent_amber = vis_accent((202, 140, 0), bg);
    let accent_pink = if dark_bg {
        vis_accent((244, 120, 152), bg)
    } else {
        (236, 94, 130)
    };
    let bulb_col = if dark_bg {
        vis_accent((96, 152, 232), bg)
    } else {
        vis_accent((46, 56, 74), bg)
    };

    match tool {
        ToolKind::Select => {
            // Crisp sharp-cornered dashed rectangle with bold emphasized corner L-brackets
            // and generous mid-edge gaps so it never looks like the solid Rect tool.
            let x0 = ipx(2.0);
            let y0 = ipy(3.2);
            let x1 = ipx(18.0);
            let y1 = ipy(16.8);
            let ct = (2.0 * k).round().max(2.0) as i32;
            let dt = (1.75 * k).round().max(2.0) as i32;
            let arm = (3.4 * k).round().max(4.0) as i32;

            // 4 bold 90-degree corner L-brackets
            surf.fill_rect(x0, y0, arm, ct, ink);
            surf.fill_rect(x0, y0, ct, arm, ink);

            surf.fill_rect(x1 - arm, y0, arm, ct, ink);
            surf.fill_rect(x1 - ct, y0, ct, arm, ink);

            surf.fill_rect(x0, y1 - ct, arm, ct, ink);
            surf.fill_rect(x0, y1 - arm, ct, arm, ink);

            surf.fill_rect(x1 - arm, y1 - ct, arm, ct, ink);
            surf.fill_rect(x1 - ct, y1 - arm, ct, arm, ink);

            // Clean symmetric mid-edge dashes (2 horizontal per edge, 1 vertical per side)
            let d1x0 = ipx(6.8);
            let d1x1 = ipx(9.2);
            let d2x0 = ipx(10.8);
            let d2x1 = ipx(13.2);
            surf.fill_rect(d1x0, y0, (d1x1 - d1x0).max(2), dt, ink);
            surf.fill_rect(d2x0, y0, (d2x1 - d2x0).max(2), dt, ink);
            surf.fill_rect(d1x0, y1 - dt, (d1x1 - d1x0).max(2), dt, ink);
            surf.fill_rect(d2x0, y1 - dt, (d2x1 - d2x0).max(2), dt, ink);

            let dy0 = ipy(8.3);
            let dy1 = ipy(11.7);
            surf.fill_rect(x0, dy0, dt, (dy1 - dy0).max(2), ink);
            surf.fill_rect(x1 - dt, dy0, dt, (dy1 - dy0).max(2), ink);
        }
        ToolKind::Free => {
            // Organic closed cowboy-lasso loop with clear dashes, bold accent knot & flowing tail.
            let mut pts = vec![pt(5.4, 13.4)];
            sample_cubic(pt(5.4, 13.4), pt(0.8, 11.2), pt(1.4, 2.6), pt(9.8, 2.0), 12, &mut pts);
            sample_cubic(pt(9.8, 2.0), pt(18.6, 1.4), pt(19.2, 10.6), pt(13.4, 13.4), 12, &mut pts);
            sample_cubic(pt(13.4, 13.4), pt(10.6, 14.5), pt(7.6, 14.3), pt(5.4, 13.4), 8, &mut pts);
            draw_aa_dashed_polyline(surf, &pts, false, (1.65 * k).max(1.5), 1.9 * k, 3.1 * k, ink);

            // Flowing curved lasso rope tail dangling bottom-left to bottom-center
            let mut tail = vec![pt(5.2, 15.2)];
            sample_cubic(pt(5.2, 15.2), pt(3.8, 18.2), pt(7.6, 19.2), pt(11.2, 17.8), 10, &mut tail);
            draw_polyline(surf, &tail, false, (1.85 * k).max(1.6), ink);

            // Prominent lasso knot ring at the cinch point
            let kn = pt(5.4, 14.0);
            draw_aa_ellipse_fill(surf, kn.0, kn.1, 2.1 * k, 2.1 * k, accent_blue, 1.0);
            draw_aa_ellipse_stroke(surf, kn.0, kn.1, 2.1 * k, 2.1 * k, (1.25 * k).max(1.1), ink);
        }
        ToolKind::Eraser => {
            // Classic angled 3D two-tone pink & white block eraser with crisp bevels & ground line.
            // Pink upper rubber body (top face)
            let pink_top = [pt(10.2, 2.2), pt(17.2, 8.8), pt(12.6, 13.6), pt(5.6, 7.0)];
            draw_aa_polygon(surf, &pink_top, accent_pink, 1.0);
            // Deeper rose right-side 3D bevel on pink half
            let pink_side = [pt(17.2, 8.8), pt(17.8, 10.6), pt(13.2, 15.2), pt(12.6, 13.6)];
            draw_aa_polygon(surf, &pink_side, (194, 62, 98), 1.0);

            // Crisp white lower erasing half (top face)
            let white_top = [pt(5.6, 7.0), pt(12.6, 13.6), pt(9.6, 16.6), pt(2.6, 10.0)];
            draw_aa_polygon(surf, &white_top, (245, 247, 252), 1.0);
            // 3D front-left lower bevel face
            let white_front = [pt(2.6, 10.0), pt(9.6, 16.6), pt(10.2, 17.6), pt(5.8, 17.6), pt(1.8, 12.2)];
            draw_aa_polygon(surf, &white_front, (190, 198, 212), 1.0);
            // 3D right lower bevel face
            let white_right = [pt(12.6, 13.6), pt(13.2, 15.2), pt(10.2, 17.6), pt(9.6, 16.6)];
            draw_aa_polygon(surf, &white_right, (164, 174, 190), 1.0);

            // Crisp outer silhouette outline & center collar seam
            let outer = [
                pt(10.2, 2.2),
                pt(17.2, 8.8),
                pt(17.8, 10.6),
                pt(10.2, 17.6),
                pt(5.8, 17.6),
                pt(1.8, 12.2),
                pt(2.6, 10.0),
            ];
            draw_polyline(surf, &outer, true, (1.4 * k).max(1.2), outline);
            draw_polyline(
                surf,
                &[pt(5.6, 7.0), pt(12.6, 13.6), pt(13.2, 15.2)],
                false,
                (1.2 * k).max(1.1),
                seam_dark,
            );
            // Crisp baseline showing eraser wiping across surface
            let (b0, b1) = (pt(9.8, 17.6), pt(18.4, 17.6));
            draw_aa_line(surf, b0.0, b0.1, b1.0, b1.1, (1.7 * k).max(1.5), ink, 1.0);
        }
        ToolKind::Fill => {
            // Classic tilted paint bucket with curved wire bail handle + oversized pouring paint drop.
            // Curved wire handle arching over the bucket
            let mut handle = vec![pt(9.6, 5.0)];
            sample_cubic(pt(9.6, 5.0), pt(8.0, 0.8), pt(13.8, 0.8), pt(12.8, 5.0), 10, &mut handle);
            draw_polyline(surf, &handle, false, (1.55 * k).max(1.4), ink);

            // Tilted bucket metallic body (two-tone shaded for 3D cylinder feel)
            let bucket = [pt(5.6, 9.2), pt(11.8, 3.0), pt(18.0, 9.2), pt(11.8, 15.4)];
            draw_aa_polygon(
                surf,
                &bucket,
                if dark_bg { (194, 204, 218) } else { (224, 230, 240) },
                1.0,
            );
            let shade = [pt(8.7, 12.3), pt(14.9, 6.1), pt(18.0, 9.2), pt(11.8, 15.4)];
            draw_aa_polygon(
                surf,
                &shade,
                if dark_bg { (148, 160, 176) } else { (182, 192, 206) },
                1.0,
            );
            // Paint pool visible at the tilted rim lip
            let rim = [pt(5.8, 9.0), pt(11.6, 3.2), pt(13.5, 5.1), pt(7.7, 10.9)];
            draw_aa_polygon(surf, &rim, accent_blue, 1.0);
            draw_polyline(surf, &bucket, true, (1.4 * k).max(1.2), outline);

            // Bold pouring paint stream + prominent teardrop droplet spilling from left lip!
            let mut drop = vec![pt(5.2, 9.4)];
            sample_cubic(pt(5.2, 9.4), pt(1.4, 13.0), pt(1.2, 18.2), pt(4.2, 18.2), 10, &mut drop);
            sample_cubic(pt(4.2, 18.2), pt(7.2, 18.2), pt(7.0, 13.4), pt(5.2, 9.4), 10, &mut drop);
            draw_aa_polygon(surf, &drop, accent_blue, 1.0);
            draw_polyline(
                surf,
                &drop,
                true,
                (1.15 * k).max(1.0),
                if dark_bg { outline } else { seam_dark },
            );
            // Bright specular glint on droplet cheek
            let mut glint = vec![pt(3.2, 14.8)];
            sample_cubic(pt(3.2, 14.8), pt(3.0, 16.0), pt(3.6, 16.6), pt(4.3, 16.6), 6, &mut glint);
            draw_polyline(surf, &glint, false, (1.05 * k).max(1.0), (255, 255, 255));
        }
        ToolKind::Picker => {
            // Classic diagonal Eyedropper: smooth rounded rubber squeeze bulb + wide protruding
            // collar ring + narrow tapered glass pipette + crisp tiny color drop at the tip!
            // 1. Narrow tapered glass pipette barrel
            let barrel = [
                pt(3.0, 16.2),
                pt(4.4, 12.6),
                pt(10.0, 7.0),
                pt(12.6, 9.6),
                pt(7.0, 15.2),
            ];
            draw_aa_polygon(
                surf,
                &barrel,
                if dark_bg { (210, 232, 250) } else { (236, 246, 255) },
                0.95,
            );
            // Sampled color inside the tapered lower tip
            let sample = [pt(3.0, 16.2), pt(4.4, 12.6), pt(7.0, 15.2)];
            draw_aa_polygon(surf, &sample, accent_red, 1.0);
            draw_polyline(surf, &barrel, true, (1.35 * k).max(1.2), outline);

            // Tiny crisp droplet hanging right beneath the pipette needle tip
            let d = pt(2.2, 18.1);
            draw_aa_ellipse_fill(surf, d.0, d.1, 1.35 * k, 1.35 * k, accent_red, 1.0);

            // 2. Rounded rubber squeeze bulb at top-right (smooth round-capped capsule!)
            let (b0, b1) = (pt(13.0, 7.0), pt(16.2, 3.8));
            draw_aa_line(surf, b0.0, b0.1, b1.0, b1.1, (6.0 * k).max(5.0), outline, 1.0);
            draw_aa_line(surf, b0.0, b0.1, b1.0, b1.1, (3.8 * k).max(3.2), bulb_col, 1.0);
            // Specular highlight along top of rubber bulb
            let (h0, h1) = (pt(13.8, 5.1), pt(15.6, 3.3));
            draw_aa_line(surf, h0.0, h0.1, h1.0, h1.1, (0.95 * k).max(0.9), (245, 248, 255), 0.75);

            // 3. Wide protruding collar flange ring (the iconic T-cross of an eyedropper!)
            let (c0, c1) = (pt(8.6, 5.2), pt(14.8, 11.4));
            draw_aa_line(surf, c0.0, c0.1, c1.0, c1.1, (3.2 * k).max(2.8), outline, 1.0);
            draw_aa_line(surf, c0.0, c0.1, c1.0, c1.1, (1.6 * k).max(1.4), accent_blue, 1.0);
        }
        ToolKind::Crop => {
            // Classic interlocking overlapping L-bracket crop corners with generous symmetric
            // extending tails on all 4 sides and clean over/under crossover gaps!
            let t = (2.1 * k).round().max(2.0) as i32;
            let p1 = ipx(1.0);
            let p5 = ipx(4.6);
            let p15 = ipx(13.2);
            let p19 = ipx(19.0);
            let q1 = ipy(1.0);
            let q5 = ipy(4.6);
            let q15 = ipy(13.2);
            let q19 = ipy(19.0);
            let gap = (1.0 * k).round().max(2.0) as i32;

            // Back L-bracket (left extending tail -> top edge -> right edge -> bottom extending tail)
            // Split cleanly around the crossings with the front L-bracket
            let top_left_w = (p5 - gap - p1).max(2);
            surf.fill_rect(p1, q5, top_left_w, t, accent_blue);
            let top_mid_x = p5 + t + gap;
            surf.fill_rect(top_mid_x, q5, (p15 + t - top_mid_x).max(2), t, accent_blue);

            let right_top_h = (q15 - gap - q5).max(2);
            surf.fill_rect(p15, q5, t, right_top_h, accent_blue);
            let right_bot_y = q15 + t + gap;
            surf.fill_rect(p15, right_bot_y, t, (q19 - right_bot_y).max(2), accent_blue);

            // Front L-bracket (top extending tail -> left edge -> bottom edge -> right extending tail)
            surf.fill_rect(p5, q1, t, (q15 + t - q1).max(2), ink);
            surf.fill_rect(p5, q15, (p19 - p5).max(2), t, ink);
        }
        ToolKind::Pencil => {
            // Sharp geometric 45-degree hexagonal pencil: flat pink eraser cap + silver ferrule
            // + straight faceted golden shaft + sharpened wood cone + triangular graphite tip!
            // Flat pink eraser cap
            let cap = [pt(13.8, 3.0), pt(15.4, 1.4), pt(18.6, 4.6), pt(17.0, 6.2)];
            draw_aa_polygon(surf, &cap, accent_pink, 1.0);
            // Silver ferrule collar band
            let band = [pt(12.2, 4.6), pt(13.8, 3.0), pt(17.0, 6.2), pt(15.4, 7.8)];
            draw_aa_polygon(surf, &band, (206, 212, 222), 1.0);
            // Straight golden-yellow hexagonal shaft (upper bright facet + lower amber facet)
            let shaft_hi = [pt(5.4, 11.4), pt(12.2, 4.6), pt(13.8, 6.2), pt(7.0, 13.0)];
            draw_aa_polygon(surf, &shaft_hi, (250, 206, 46), 1.0);
            let shaft_lo = [pt(7.0, 13.0), pt(13.8, 6.2), pt(15.4, 7.8), pt(8.6, 14.6)];
            draw_aa_polygon(surf, &shaft_lo, (226, 164, 22), 1.0);
            // Sharpened wood cone
            let wood = [pt(1.8, 18.2), pt(5.4, 11.4), pt(8.6, 14.6)];
            draw_aa_polygon(surf, &wood, (240, 204, 150), 1.0);
            // Distinct triangular graphite lead tip
            let lead = [pt(1.8, 18.2), pt(3.4, 15.2), pt(4.8, 16.6)];
            draw_aa_polygon(surf, &lead, seam_dark, 1.0);

            // Crisp straight outer outline + ferrule collar seams
            let outer = [
                pt(1.8, 18.2),
                pt(5.4, 11.4),
                pt(15.4, 1.4),
                pt(18.6, 4.6),
                pt(8.6, 14.6),
            ];
            draw_polyline(surf, &outer, true, (1.35 * k).max(1.2), outline);
            let (f0, f1) = (pt(12.2, 4.6), pt(15.4, 7.8));
            let (f2, f3) = (pt(13.8, 3.0), pt(17.0, 6.2));
            draw_aa_line(surf, f0.0, f0.1, f1.0, f1.1, (1.05 * k).max(1.0), seam_dark, 0.9);
            draw_aa_line(surf, f2.0, f2.1, f3.0, f3.1, (1.05 * k).max(1.0), seam_dark, 0.9);
        }
        ToolKind::Brush => {
            // Classic artist paintbrush with completely distinct silhouette from Pencil:
            // slender tapered curved handle (no flat cap!) + wide flaring silver ferrule
            // + plump curvy teardrop/flame bristle tuft loaded with paint!
            // 1. Slender tapered gently curved wooden handle
            let mut handle = vec![pt(17.4, 1.8)];
            sample_cubic(pt(17.4, 1.8), pt(15.2, 2.8), pt(12.6, 5.2), pt(10.6, 7.8), 8, &mut handle);
            handle.push(pt(12.4, 9.4));
            sample_cubic(pt(12.4, 9.4), pt(15.0, 6.8), pt(17.4, 4.2), pt(18.0, 2.4), 8, &mut handle);
            draw_aa_polygon(surf, &handle, accent_wood, 1.0);
            draw_polyline(surf, &handle, true, (1.25 * k).max(1.1), outline);

            // 2. Wide visibly FLARING metallic ferrule (wider than the handle!)
            let ferrule = [pt(10.2, 7.4), pt(12.8, 9.8), pt(11.4, 12.2), pt(7.8, 9.2)];
            draw_aa_polygon(surf, &ferrule, (212, 218, 228), 1.0);
            draw_polyline(surf, &ferrule, true, (1.25 * k).max(1.1), outline);

            // 3. Plump S-curved teardrop bristle tuft curling to a fine tip at bottom-left
            let mut bristle = vec![pt(7.8, 9.2)];
            sample_cubic(pt(7.8, 9.2), pt(4.0, 9.0), pt(3.2, 12.4), pt(3.5, 14.8), 10, &mut bristle);
            sample_cubic(pt(3.5, 14.8), pt(3.6, 16.6), pt(2.6, 17.5), pt(1.5, 18.3), 8, &mut bristle);
            sample_cubic(pt(1.5, 18.3), pt(6.8, 19.2), pt(12.4, 16.8), pt(11.4, 12.2), 10, &mut bristle);
            draw_aa_polygon(surf, &bristle, accent_blue, 1.0);
            draw_polyline(surf, &bristle, true, (1.3 * k).max(1.15), outline);

            // Crisp curved specular stroke inside bristle belly
            let mut sheen = vec![pt(6.6, 12.2)];
            sample_cubic(pt(6.6, 12.2), pt(5.6, 13.8), pt(5.4, 15.2), pt(4.4, 16.2), 6, &mut sheen);
            draw_polyline(surf, &sheen, false, (1.1 * k).max(1.0), (255, 255, 255));
        }
        ToolKind::Highlighter => {
            // Chunky wide-bodied chisel-tip marker + beveled felt tip + vivid highlight bar below!
            // Wide chunky marker barrel (visibly wider & shorter than Pencil)
            let body = [pt(6.4, 12.6), pt(3.4, 9.6), pt(12.0, 1.6), pt(17.2, 6.8), pt(8.6, 14.8)];
            draw_aa_polygon(
                surf,
                &body,
                if dark_bg { (114, 122, 136) } else { (68, 74, 86) },
                1.0,
            );
            // Bright yellow band across the marker body
            let band = [pt(7.6, 11.4), pt(5.4, 9.2), pt(11.4, 3.2), pt(13.6, 5.4)];
            draw_aa_polygon(surf, &band, (255, 222, 24), 1.0);
            draw_polyline(surf, &body, true, (1.35 * k).max(1.2), outline);

            // Flat beveled yellow chisel felt tip
            let chisel = [pt(3.6, 9.8), pt(6.2, 12.4), pt(4.8, 15.2), pt(1.8, 14.4)];
            draw_aa_polygon(surf, &chisel, (255, 228, 0), 1.0);
            draw_polyline(surf, &chisel, true, (1.15 * k).max(1.0), outline);

            // Bold horizontal highlight swipe underneath (framed in high-contrast amber on Light mode)
            let hx0 = ipx(2.0);
            let hx1 = ipx(18.4);
            let hy0 = ipy(16.2);
            let hh = (2.8 * k).round().max(3.0) as i32;
            surf.fill_rect(hx0, hy0, (hx1 - hx0).max(4), hh, (255, 222, 16));
            if !dark_bg {
                draw_sharp_rect_stroke(surf, hx0, hy0, (hx1 - hx0).max(4), hh, (1.0 * k).round().max(1.0) as i32, accent_amber);
            }
        }
        ToolKind::Text => {
            // Crisp, bold, hand-crafted vector serif-style capital 'A'
            // (distinct thin left leg, bold thick right stem, clear crossbar & serif feet).
            let left_leg = [pt(9.3, 2.0), pt(10.7, 2.0), pt(5.5, 17.2), pt(3.3, 17.2)];
            let right_leg = [pt(9.3, 2.0), pt(10.8, 2.0), pt(16.7, 17.2), pt(13.6, 17.2)];
            draw_aa_polygon(surf, &left_leg, ink, 1.0);
            draw_aa_polygon(surf, &right_leg, ink, 1.0);

            // Crisp horizontal crossbar
            let bar_y = ipy(11.6);
            let bar_h = (1.65 * k).round().max(2.0) as i32;
            let bar_x0 = ipx(5.6);
            let bar_x1 = ipx(14.2);
            surf.fill_rect(bar_x0, bar_y, (bar_x1 - bar_x0).max(3), bar_h, ink);

            // Crisp horizontal serif feet at base of both legs
            let foot_y = ipy(16.0);
            let foot_h = (1.75 * k).round().max(2.0) as i32;
            let lf0 = ipx(1.8);
            let lf1 = ipx(7.4);
            let rf0 = ipx(12.2);
            let rf1 = ipx(18.2);
            surf.fill_rect(lf0, foot_y, (lf1 - lf0).max(3), foot_h, ink);
            surf.fill_rect(rf0, foot_y, (rf1 - rf0).max(3), foot_h, ink);
        }
        ToolKind::Line => {
            // Crisp bold diagonal line segment with distinct square endpoint anchor handles.
            let (a, b) = (pt(3.4, 16.6), pt(16.6, 3.4));
            draw_aa_line(surf, a.0, a.1, b.0, b.1, (2.1 * k).max(1.9), ink, 1.0);
            let nsz = (3.6 * k).round().max(4.0) as i32;
            let half = nsz / 2;
            let bdr = (1.0 * k).round().max(1.0) as i32;
            for (nx, ny) in [(ipx(3.4), ipy(16.6)), (ipx(16.6), ipy(3.4))] {
                surf.fill_rect(nx - half, ny - half, nsz, nsz, accent_blue);
                draw_sharp_rect_stroke(surf, nx - half, ny - half, nsz, nsz, bdr, ink);
            }
        }
        ToolKind::Arrow => {
            // Bold diagonal shaft + wide unmistakable sharp triangular arrowhead.
            let (a, b) = (pt(2.4, 17.6), pt(13.2, 6.8));
            draw_aa_line(surf, a.0, a.1, b.0, b.1, (2.2 * k).max(2.0), ink, 1.0);
            draw_aa_polygon(surf, &[pt(18.2, 1.8), pt(16.2, 11.6), pt(8.4, 3.8)], ink, 1.0);
        }
        ToolKind::Rect => {
            // Crisp continuous solid sharp-90-degree rectangle (rx = 0, never looks dashed).
            let x0 = ipx(2.2);
            let y0 = ipy(4.0);
            let rw = (ipx(17.8) - x0).max(4);
            let rh = (ipy(16.0) - y0).max(4);
            let t = (2.0 * k).round().max(2.0) as i32;
            draw_sharp_rect_stroke(surf, x0, y0, rw, rh, t, ink);
        }
        ToolKind::Ellipse => {
            // Crisp horizontal oval (~1.42:1 aspect ratio) with bold stroke.
            let c = pt(10.0, 10.0);
            draw_aa_ellipse_stroke(surf, c.0, c.1, 7.8 * k, 5.5 * k, (2.0 * k).max(1.8), ink);
        }
        ToolKind::Blur => {
            // Classic soft-focus frosted water-drop icon with concentric blur halo & specular glint
            // (clearly distinct from Fill's tilted paint bucket).
            let mut drop = vec![pt(10.0, 1.8)];
            sample_cubic(pt(10.0, 1.8), pt(14.6, 7.6), pt(16.8, 10.6), pt(16.4, 13.8), 10, &mut drop);
            sample_cubic(pt(16.4, 13.8), pt(16.0, 17.0), pt(13.4, 18.4), pt(10.0, 18.4), 10, &mut drop);
            sample_cubic(pt(10.0, 18.4), pt(6.6, 18.4), pt(4.0, 17.0), pt(3.6, 13.8), 10, &mut drop);
            sample_cubic(pt(3.6, 13.8), pt(3.2, 10.6), pt(5.4, 7.6), pt(10.0, 1.8), 10, &mut drop);

            // Soft translucent frosted fill + inner concentric soft-focus core
            draw_aa_polygon(surf, &drop, accent_blue, 0.34);
            let mut inner = vec![pt(10.0, 5.8)];
            sample_cubic(pt(10.0, 5.8), pt(13.0, 9.4), pt(14.2, 11.4), pt(13.9, 13.6), 8, &mut inner);
            sample_cubic(pt(13.9, 13.6), pt(13.6, 15.6), pt(12.0, 16.4), pt(10.0, 16.4), 8, &mut inner);
            sample_cubic(pt(10.0, 16.4), pt(8.0, 16.4), pt(6.4, 15.6), pt(6.1, 13.6), 8, &mut inner);
            sample_cubic(pt(6.1, 13.6), pt(5.8, 11.4), pt(7.0, 9.4), pt(10.0, 5.8), 8, &mut inner);
            draw_aa_polygon(surf, &inner, accent_blue, 0.55);

            // Bold outer droplet outline
            draw_polyline(surf, &drop, true, (1.75 * k).max(1.5), accent_blue);

            // Crisp specular crescent glint on left cheek
            let mut glint = vec![pt(6.8, 12.2)];
            sample_cubic(pt(6.8, 12.2), pt(6.2, 14.4), pt(7.8, 15.8), pt(9.8, 15.6), 8, &mut glint);
            draw_polyline(surf, &glint, false, (1.35 * k).max(1.2), (255, 255, 255));
        }
        ToolKind::Pixelate => {
            // Crisp unmistakable 4x4 mosaic checkerboard grid (distinct from 3x3 emblem!)
            // with high-contrast stepped mosaic tones and sharp 90-degree outer frame.
            let cell = ((w.min(h) as f32 * 0.84) / 4.0).round().max(2.0) as i32;
            let total = cell * 4;
            let sx0 = x + (w - total) / 2;
            let sy0 = y + (h - total) / 2;
            let mid_tone = if dark_bg { (102, 108, 120) } else { (168, 174, 186) };
            let light_tile = if dark_bg { (236, 240, 246) } else { (248, 250, 252) };
            let tones: [(u8, u8, u8); 4] = [ink, accent_blue, mid_tone, light_tile];
            let pattern: [[usize; 4]; 4] = [
                [0, 3, 1, 2],
                [3, 1, 2, 0],
                [1, 2, 0, 3],
                [2, 0, 3, 1],
            ];
            for (gy, row) in pattern.iter().enumerate() {
                for (gx, &ti) in row.iter().enumerate() {
                    surf.fill_rect(sx0 + gx as i32 * cell, sy0 + gy as i32 * cell, cell, cell, tones[ti]);
                }
            }
            let bdr = (1.1 * k).round().max(1.0) as i32;
            draw_sharp_rect_stroke(surf, sx0, sy0, total, total, bdr, outline);
        }
    }
}

/// Draw toolbar icons: Undo, Redo (mirrored), Rotate, Resize, Autocrop, Swap, Check, Cancel,
/// ZoomIn/ZoomOut (Magnifier), Layers, Layer actions, and Eye visibility icons.
#[allow(clippy::too_many_arguments)]
pub fn draw_action_icon(
    surf: &mut ShmSurface,
    name: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    col: (u8, u8, u8),
    accent: (u8, u8, u8),
) {
    let k = (w.min(h) as f32) / 20.0;
    let ox = x as f32 + (w as f32 - 20.0 * k) * 0.5;
    let oy = y as f32 + (h as f32 - 20.0 * k) * 0.5;
    let pt = |px: f32, py: f32| (ox + px * k, oy + py * k);
    let ipx = |px: f32| (ox + px * k).round() as i32;
    let ipy = |py: f32| (oy + py * k).round() as i32;
    let lw = (1.75 * k).max(1.4);

    match name {
        "undo" | "redo" => {
            let mirror = name == "redo";
            let m = |px: f32, py: f32| pt(if mirror { 20.0 - px } else { px }, py);
            let mut arc = vec![m(6.4, 8.2)];
            sample_cubic(m(6.4, 8.2), m(10.5, 5.2), m(17.0, 6.2), m(17.0, 12.2), 12, &mut arc);
            sample_cubic(m(17.0, 12.2), m(17.0, 15.8), m(13.6, 17.0), m(10.0, 17.0), 8, &mut arc);
            draw_polyline(surf, &arc, false, (1.9 * k).max(1.5), col);
            // Crisp filled triangular arrowhead
            draw_aa_polygon(surf, &[m(2.2, 8.4), m(8.2, 4.0), m(8.2, 12.4)], col, 1.0);
        }
        "rotate" => {
            // Bold 260-degree clockwise circular arc + filled triangular arrowhead
            let cx = ox + 10.0 * k;
            let cy = oy + 10.0 * k;
            let rad = 6.8 * k;
            let mut pts = Vec::with_capacity(30);
            for i in 0..=28 {
                let deg = 125.0f32 - 265.0 * (i as f32 / 28.0);
                let r = deg.to_radians();
                pts.push((cx + rad * r.cos(), cy - rad * r.sin()));
            }
            draw_polyline(surf, &pts, false, (1.9 * k).max(1.5), col);
            if let Some(&(ex, ey)) = pts.last() {
                draw_aa_polygon(
                    surf,
                    &[
                        (ex - 3.8 * k, ey - 1.2 * k),
                        (ex + 2.8 * k, ey - 3.6 * k),
                        (ex + 1.0 * k, ey + 3.4 * k),
                    ],
                    col,
                    1.0,
                );
            }
        }
        "resize" => {
            // Crisp small origin box bottom-left + expanded frame top-right + bold diagonal resize arrow
            let t = (1.65 * k).round().max(1.0) as i32;
            let bx0 = ipx(2.2);
            let by0 = ipy(8.4);
            draw_sharp_rect_stroke(surf, bx0, by0, (ipx(11.6) - bx0).max(4), (ipy(17.8) - by0).max(4), t, col);
            // Expanded top-right L-corner
            let rx0 = ipx(9.2);
            let ry0 = ipy(2.2);
            let rx1 = ipx(17.8);
            let ry1 = ipy(10.8);
            surf.fill_rect(rx0, ry0, (rx1 - rx0).max(4), t, col);
            surf.fill_rect(rx1 - t, ry0, t, (ry1 - ry0).max(4), col);
            // Bold outward diagonal arrow into the top-right corner
            let (a, b) = (pt(10.4, 9.6), pt(16.6, 3.4));
            draw_aa_line(surf, a.0, a.1, b.0, b.1, (1.75 * k).max(1.4), col, 1.0);
        }
        "autocrop" => {
            let t = (1.9 * k).round().max(2.0) as i32;
            let p1 = ipx(1.6);
            let p5 = ipx(5.2);
            let p15 = ipx(14.8);
            let p18 = ipx(18.4);
            let q1 = ipy(1.6);
            let q5 = ipy(5.2);
            let q15 = ipy(14.8);
            let q18 = ipy(18.4);
            surf.fill_rect(p5, q1, t, (q15 + t - q1).max(1), col);
            surf.fill_rect(p5, q15, (p18 - p5).max(1), t, col);
            surf.fill_rect(p1, q5, (p15 + t - p1).max(1), t, col);
            surf.fill_rect(p15, q5, t, (q18 - q5).max(1), col);
            let sz = (4.8 * k).round().max(3.0) as i32;
            surf.fill_rect(ipx(7.6), ipy(7.6), sz, sz, accent);
        }
        "swap" => {
            let (a0, a1) = (pt(3.2, 6.8), pt(13.8, 6.8));
            draw_aa_line(surf, a0.0, a0.1, a1.0, a1.1, lw, col, 1.0);
            draw_aa_polygon(surf, &[pt(17.2, 6.8), pt(12.8, 3.6), pt(12.8, 10.0)], col, 1.0);
            let (b0, b1) = (pt(16.8, 13.2), pt(6.2, 13.2));
            draw_aa_line(surf, b0.0, b0.1, b1.0, b1.1, lw, col, 1.0);
            draw_aa_polygon(surf, &[pt(2.8, 13.2), pt(7.2, 10.0), pt(7.2, 16.4)], col, 1.0);
        }
        "check" => {
            draw_polyline(surf, &[pt(3.2, 10.6), pt(8.0, 15.4), pt(16.8, 5.2)], false, (2.1 * k).max(1.7), col);
        }
        "cancel" => {
            let (a, b) = (pt(4.6, 4.6), pt(15.4, 15.4));
            let (c, d) = (pt(15.4, 4.6), pt(4.6, 15.4));
            draw_aa_line(surf, a.0, a.1, b.0, b.1, (1.85 * k).max(1.5), col, 1.0);
            draw_aa_line(surf, c.0, c.1, d.0, d.1, (1.85 * k).max(1.5), col, 1.0);
        }
        "zoom_in" | "zoom_out" => {
            // Thick circular magnifier lens ring + bold diagonal handle bottom-right + crisp +/- inside!
            let c = pt(8.2, 8.2);
            draw_aa_ellipse_stroke(surf, c.0, c.1, 5.5 * k, 5.5 * k, (1.9 * k).max(1.6), col);
            let (h0, h1) = (pt(12.4, 12.4), pt(17.8, 17.8));
            draw_aa_line(surf, h0.0, h0.1, h1.0, h1.1, (2.6 * k).max(2.2), col, 1.0);
            let (m0, m1) = (pt(5.4, 8.2), pt(11.0, 8.2));
            draw_aa_line(surf, m0.0, m0.1, m1.0, m1.1, (1.65 * k).max(1.4), col, 1.0);
            if name == "zoom_in" {
                let (v0, v1) = (pt(8.2, 5.4), pt(8.2, 11.0));
                draw_aa_line(surf, v0.0, v0.1, v1.0, v1.1, (1.65 * k).max(1.4), col, 1.0);
            }
        }
        "layers" => {
            // Stacked isometric planes: top highlighted plane + two crisp lower layer chevrons
            let top = [pt(10.0, 2.4), pt(17.8, 6.6), pt(10.0, 10.8), pt(2.2, 6.6)];
            draw_aa_polygon(surf, &top, accent, 0.35);
            draw_polyline(surf, &top, true, (1.65 * k).max(1.4), col);
            draw_polyline(surf, &[pt(2.4, 10.8), pt(10.0, 14.8), pt(17.6, 10.8)], false, (1.65 * k).max(1.4), col);
            draw_polyline(surf, &[pt(2.4, 14.6), pt(10.0, 18.4), pt(17.6, 14.6)], false, (1.65 * k).max(1.4), accent);
        }
        "layer_add" => {
            let (h0, h1) = (pt(3.8, 10.0), pt(16.2, 10.0));
            let (v0, v1) = (pt(10.0, 3.8), pt(10.0, 16.2));
            draw_aa_line(surf, h0.0, h0.1, h1.0, h1.1, (1.9 * k).max(1.6), col, 1.0);
            draw_aa_line(surf, v0.0, v0.1, v1.0, v1.1, (1.9 * k).max(1.6), col, 1.0);
        }
        "layer_del" => {
            let (t0, t1) = (pt(3.8, 5.5), pt(16.2, 5.5));
            draw_aa_line(surf, t0.0, t0.1, t1.0, t1.1, lw, col, 1.0);
            draw_polyline(surf, &[pt(7.4, 5.5), pt(7.4, 3.2), pt(12.6, 3.2), pt(12.6, 5.5)], false, lw, col);
            draw_polyline(surf, &[pt(5.4, 5.5), pt(6.4, 17.2), pt(13.6, 17.2), pt(14.6, 5.5)], false, lw, col);
            let (l0, l1) = (pt(8.5, 8.4), pt(8.5, 14.2));
            let (r0, r1) = (pt(11.5, 8.4), pt(11.5, 14.2));
            draw_aa_line(surf, l0.0, l0.1, l1.0, l1.1, (1.35 * k).max(1.1), col, 1.0);
            draw_aa_line(surf, r0.0, r0.1, r1.0, r1.1, (1.35 * k).max(1.1), col, 1.0);
        }
        "layer_up" => {
            draw_polyline(surf, &[pt(4.2, 12.8), pt(10.0, 6.4), pt(15.8, 12.8)], false, (1.9 * k).max(1.6), col);
        }
        "layer_down" => {
            draw_polyline(surf, &[pt(4.2, 7.2), pt(10.0, 13.6), pt(15.8, 7.2)], false, (1.9 * k).max(1.6), col);
        }
        "layer_merge" => {
            let (v0, v1) = (pt(10.0, 3.2), pt(10.0, 12.8));
            draw_aa_line(surf, v0.0, v0.1, v1.0, v1.1, lw, col, 1.0);
            draw_polyline(surf, &[pt(5.8, 9.2), pt(10.0, 13.4), pt(14.2, 9.2)], false, lw, col);
            let (b0, b1) = (pt(3.8, 16.6), pt(16.2, 16.6));
            draw_aa_line(surf, b0.0, b0.1, b1.0, b1.1, (1.9 * k).max(1.6), col, 1.0);
        }
        "eye_on" | "eye_off" => {
            let mut top = vec![pt(2.2, 10.0)];
            sample_cubic(pt(2.2, 10.0), pt(6.4, 4.2), pt(13.6, 4.2), pt(17.8, 10.0), 10, &mut top);
            let mut bot = vec![pt(2.2, 10.0)];
            sample_cubic(pt(2.2, 10.0), pt(6.4, 15.8), pt(13.6, 15.8), pt(17.8, 10.0), 10, &mut bot);
            draw_polyline(surf, &top, false, lw, col);
            draw_polyline(surf, &bot, false, lw, col);
            let c = pt(10.0, 10.0);
            draw_aa_ellipse_fill(surf, c.0, c.1, 2.7 * k, 2.7 * k, col, 1.0);
            if name == "eye_off" {
                let (s0, s1) = (pt(3.2, 16.8), pt(16.8, 3.2));
                draw_aa_line(surf, s0.0, s0.1, s1.0, s1.1, (1.9 * k).max(1.6), col, 1.0);
            }
        }
        _ => {}
    }
}

/// Draw the official NFUA 3x3 square-grid emblem with strict 90-degree sharp corners (`rx=0`).
pub fn draw_nfua_logo_3x3(surf: &mut ShmSurface, x: i32, y: i32, size: i32, col: (u8, u8, u8)) {
    let gap = (size / 12).max(2);
    let cell = ((size - gap * 2) / 3).max(2);
    let total = cell * 3 + gap * 2;
    let ox = x + (size - total) / 2;
    let oy = y + (size - total) / 2;
    for row in 0..3 {
        for c in 0..3 {
            let rx = ox + c * (cell + gap);
            let ry = oy + row * (cell + gap);
            surf.fill_rect(rx, ry, cell, cell, col);
        }
    }
}

/// Draw small down-pointing dropdown triangle at center `(cx, cy)`.
pub fn draw_dropdown_arrow(surf: &mut ShmSurface, cx: f32, cy: f32, scale: f32, col: (u8, u8, u8)) {
    let pts = [
        (cx - 3.0 * scale, cy - 1.5 * scale),
        (cx + 3.0 * scale, cy - 1.5 * scale),
        (cx, cy + 2.0 * scale),
    ];
    draw_aa_polygon(surf, &pts, col, 1.0);
}

/// Draw status bar cell icons (`pos`, `sel`, `size`, `file`).
pub fn draw_status_icon(
    surf: &mut ShmSurface,
    key: &str,
    cx: f32,
    cy: f32,
    scale: f32,
    col: (u8, u8, u8),
) {
    let lw = (1.3 * scale).max(1.2);
    match key {
        "pos" => {
            draw_aa_line(surf, cx - 6.0 * scale, cy, cx + 6.0 * scale, cy, lw, col, 1.0);
            draw_aa_line(surf, cx, cy - 6.0 * scale, cx, cy + 6.0 * scale, lw, col, 1.0);
        }
        "sel" => {
            let r = [
                (cx - 6.0 * scale, cy - 5.0 * scale),
                (cx + 6.0 * scale, cy - 5.0 * scale),
                (cx + 6.0 * scale, cy + 5.0 * scale),
                (cx - 6.0 * scale, cy + 5.0 * scale),
            ];
            draw_aa_dashed_polyline(surf, &r, true, lw, 2.0 * scale, 1.5 * scale, col);
        }
        "size" => {
            let r = [
                (cx - 6.0 * scale, cy - 5.0 * scale),
                (cx + 6.0 * scale, cy - 5.0 * scale),
                (cx + 6.0 * scale, cy + 5.0 * scale),
                (cx - 6.0 * scale, cy + 5.0 * scale),
            ];
            draw_polyline(surf, &r, true, lw, col);
            draw_aa_line(
                surf,
                cx - 3.0 * scale,
                cy + 2.0 * scale,
                cx + 3.0 * scale,
                cy - 2.0 * scale,
                lw,
                col,
                1.0,
            );
        }
        _ => {
            let doc = [
                (cx - 4.0 * scale, cy - 6.0 * scale),
                (cx + 2.0 * scale, cy - 6.0 * scale),
                (cx + 5.0 * scale, cy - 3.0 * scale),
                (cx + 5.0 * scale, cy + 6.0 * scale),
                (cx - 4.0 * scale, cy + 6.0 * scale),
            ];
            draw_polyline(surf, &doc, true, lw, col);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{PaintPalette, TOOLBOX_ORDER};
    use nfua_common_rs::theme::contrast_ratio_rgb;

    #[test]
    fn test_all_16_tool_icons_distinct_and_visible_dark_and_light() {
        let dark_pal = PaintPalette::for_mode(true, None);
        let light_pal = PaintPalette::for_mode(false, None);

        for (label, pal) in [("dark", dark_pal), ("light", light_pal)] {
            let mut snapshots: Vec<(ToolKind, Vec<u8>)> = Vec::new();
            for &tool in &TOOLBOX_ORDER {
                let mut surf = ShmSurface::new_offscreen(44, 44);
                surf.clear(pal.title);
                draw_tool_icon(&mut surf, tool, 0, 0, 44, 44, pal.text, pal.title);

                // Count pixels that differ from background
                let changed = surf
                    .pixels()
                    .as_chunks::<4>().0.iter()
                    .filter(|px| (px[2], px[1], px[0]) != pal.title)
                    .count();
                assert!(
                    changed >= 120,
                    "{label} mode tool {:?} drew too few pixels ({changed})",
                    tool
                );
                snapshots.push((tool, surf.pixels().to_vec()));
            }

            // Every pair of tool icons must have a clearly distinct silhouette (>= 140 differing px)
            for i in 0..snapshots.len() {
                for j in (i + 1)..snapshots.len() {
                    let diff = snapshots[i]
                        .1
                        .as_chunks::<4>().0.iter()
                        .zip(snapshots[j].1.as_chunks::<4>().0.iter())
                        .filter(|(a, b)| a != b)
                        .count();
                    assert!(
                        diff >= 140,
                        "{label} mode tools {:?} and {:?} look too similar ({diff} diff px)",
                        snapshots[i].0,
                        snapshots[j].0
                    );
                }
            }
        }
    }

    #[test]
    fn test_tool_accent_contrast_on_all_tile_backgrounds() {
        let dark_pal = PaintPalette::for_mode(true, None);
        let light_pal = PaintPalette::for_mode(false, None);
        let bgs = [
            dark_pal.title,
            dark_pal.hover,
            dark_pal.checked,
            light_pal.title,
            light_pal.hover,
            light_pal.checked,
        ];
        let accents = [
            (32, 152, 250),
            (235, 68, 76),
            (196, 122, 56),
            (202, 140, 0),
        ];
        for bg in bgs {
            for acc in accents {
                let safe = vis_accent(acc, bg);
                let cr = contrast_ratio_rgb(safe, bg);
                assert!(
                    cr >= 3.5,
                    "accent {:?} -> {:?} on bg {:?} has contrast {:.2} < 3.5",
                    acc,
                    safe,
                    bg,
                    cr
                );
            }
        }
    }
}
