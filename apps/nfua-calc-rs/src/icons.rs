//! Hard-pixel vector line icons matching `nfua-calc`'s `ui.py::draw_icon` 1:1.

use nfua_common_rs::shm_surface::ShmSurface;

fn px(v: f32, scale: f32) -> i32 {
    (v * scale).round().max(1.0) as i32
}

pub fn draw_line_thick(
    surf: &mut ShmSurface,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    lw: i32,
    col: (u8, u8, u8),
) {
    let t = lw.max(1);
    let half = t / 2;
    if x0 == x1 {
        let top = y0.min(y1) - half;
        let bot = y0.max(y1) + (t - half);
        surf.fill_rect(x0 - half, top, t, bot - top, col);
        return;
    }
    if y0 == y1 {
        let left = x0.min(x1) - half;
        let right = x0.max(x1) + (t - half);
        surf.fill_rect(left, y0 - half, right - left, t, col);
        return;
    }
    let mut x = x0;
    let mut y = y0;
    let dx = (x1 - x0).abs();
    let dy = -(y1 - y0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    loop {
        surf.fill_rect(x - half, y - half, t, t, col);
        if x == x1 && y == y1 {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x += sx;
        }
        if e2 <= dx {
            err += dx;
            y += sy;
        }
    }
}

pub fn draw_circle_outline(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    rad: i32,
    lw: i32,
    col: (u8, u8, u8),
) {
    let t = lw.max(1);
    let r_out = rad as f32 + (t as f32) * 0.5;
    let r_in = (rad as f32 - (t as f32) * 0.5).max(0.0);
    let r_out2 = r_out * r_out;
    let r_in2 = r_in * r_in;
    let span = rad + t + 1;
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for dy in -span..=span {
        let py = cy + dy;
        if py < 0 || py >= bh {
            continue;
        }
        let dy2 = (dy as f32) * (dy as f32);
        for dx in -span..=span {
            let px_x = cx + dx;
            if px_x < 0 || px_x >= bw {
                continue;
            }
            let d2 = (dx as f32) * (dx as f32) + dy2;
            if d2 <= r_out2 && d2 >= r_in2 {
                let off = ((py as usize) * stride + px_x as usize) * 4;
                buf[off] = col.2;
                buf[off + 1] = col.1;
                buf[off + 2] = col.0;
                buf[off + 3] = 255;
            }
        }
    }
}

pub fn fill_circle(surf: &mut ShmSurface, cx: i32, cy: i32, rad: i32, col: (u8, u8, u8)) {
    let r2 = (rad as f32 + 0.35) * (rad as f32 + 0.35);
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for dy in -rad..=rad {
        let py = cy + dy;
        if py < 0 || py >= bh {
            continue;
        }
        let dy2 = (dy as f32) * (dy as f32);
        for dx in -rad..=rad {
            let px_x = cx + dx;
            if px_x < 0 || px_x >= bw {
                continue;
            }
            if (dx as f32) * (dx as f32) + dy2 <= r2 {
                let off = ((py as usize) * stride + px_x as usize) * 4;
                buf[off] = col.2;
                buf[off + 1] = col.1;
                buf[off + 2] = col.0;
                buf[off + 3] = 255;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_icon(
    surf: &mut ShmSurface,
    name: &str,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    scale: f32,
    col: (u8, u8, u8),
) {
    let lw = scale.round().max(1.0) as i32;
    let cx = rx + rw / 2;
    let cy = ry + rh / 2;
    let pt = |x: f32, y: f32| -> (i32, i32) {
        (cx + (x * scale).round() as i32, cy + (y * scale).round() as i32)
    };
    let line = |surf: &mut ShmSurface, x0: f32, y0: f32, x1: f32, y1: f32| {
        let (ax, ay) = pt(x0, y0);
        let (bx, by) = pt(x1, y1);
        draw_line_thick(surf, ax, ay, bx, by, lw, col);
    };
    let rect_outline = |surf: &mut ShmSurface, x: f32, y: f32, w: f32, h: f32| {
        let (ax, ay) = pt(x, y);
        let rw_p = px(w, scale);
        let rh_p = px(h, scale);
        surf.stroke_rect(ax, ay, rw_p + lw, rh_p + lw, lw, col);
    };

    match name {
        "menu" => {
            for dy in [-5.0f32, 0.0, 5.0] {
                let (x, y) = pt(-8.0, dy);
                surf.fill_rect(x, y, px(16.0, scale), lw, col);
            }
        }
        "history" => {
            let rad = (7.0 * scale).round() as i32;
            draw_circle_outline(surf, cx, cy, rad, lw, col);
            line(surf, 0.0, -4.0, 0.0, 0.0);
            line(surf, 0.0, 0.0, 3.0, 2.0);
        }
        "backspace" => {
            let pts = [(-9.0, 0.0), (-4.0, -6.0), (9.0, -6.0), (9.0, 6.0), (-4.0, 6.0)];
            for i in 0..pts.len() {
                let (x0, y0) = pts[i];
                let (x1, y1) = pts[(i + 1) % pts.len()];
                line(surf, x0, y0, x1, y1);
            }
            line(surf, -1.0, -3.0, 5.0, 3.0);
            line(surf, -1.0, 3.0, 5.0, -3.0);
        }
        "ontop" => {
            rect_outline(surf, -8.0, -6.0, 16.0, 12.0);
            line(surf, -3.0, 3.0, 4.0, -3.0);
            line(surf, 4.0, -3.0, 0.0, -3.0);
            line(surf, 4.0, -3.0, 4.0, 1.0);
        }
        "offtop" => {
            rect_outline(surf, -8.0, -6.0, 16.0, 12.0);
            line(surf, 4.0, -3.0, -3.0, 3.0);
            line(surf, -3.0, 3.0, 1.0, 3.0);
            line(surf, -3.0, 3.0, -3.0, -1.0);
        }
        "swap" => {
            line(surf, -4.0, -7.0, -4.0, 7.0);
            line(surf, -4.0, -7.0, -7.0, -4.0);
            line(surf, -4.0, -7.0, -1.0, -4.0);
            line(surf, 4.0, -7.0, 4.0, 7.0);
            line(surf, 4.0, 7.0, 1.0, 4.0);
            line(surf, 4.0, 7.0, 7.0, 4.0);
        }
        "chevron" => {
            line(surf, -4.0, -2.0, 0.0, 2.0);
            line(surf, 0.0, 2.0, 4.0, -2.0);
        }
        "trash" => {
            line(surf, -7.0, -5.0, 7.0, -5.0);
            rect_outline(surf, -5.0, -5.0, 10.0, 12.0);
            line(surf, -2.0, -7.0, 2.0, -7.0);
            line(surf, -2.0, -2.0, -2.0, 4.0);
            line(surf, 2.0, -2.0, 2.0, 4.0);
        }
        "keypad" => {
            let d = px(3.0, scale).max(2);
            for ix in [-6.0f32, -1.0, 4.0] {
                for iy in [-6.0f32, -1.0, 4.0] {
                    let (x, y) = pt(ix, iy);
                    surf.fill_rect(x, y, d, d, col);
                }
            }
        }
        "bits" => {
            let d = px(3.0, scale).max(2);
            for ix in 0..4 {
                for iy in 0..3 {
                    let on = matches!((ix, iy), (0, 0) | (2, 0) | (1, 1) | (3, 1) | (0, 2) | (1, 2));
                    let (x, y) = pt(-8.0 + (ix as f32) * 4.5, -6.0 + (iy as f32) * 5.0);
                    if on {
                        surf.fill_rect(x, y, d, d, col);
                    } else {
                        surf.stroke_rect(x, y, d, d, lw, col);
                    }
                }
            }
        }
        "bitwise" => {
            line(surf, -7.0, -4.0, -2.0, -4.0);
            line(surf, -7.0, 4.0, -2.0, 4.0);
            line(surf, -2.0, -6.0, -2.0, 6.0);
            line(surf, -2.0, -6.0, 3.0, -6.0);
            line(surf, -2.0, 6.0, 3.0, 6.0);
            line(surf, 3.0, -6.0, 7.0, 0.0);
            line(surf, 3.0, 6.0, 7.0, 0.0);
        }
        "bitshift" => {
            line(surf, -7.0, 0.0, 7.0, 0.0);
            line(surf, 7.0, 0.0, 3.0, -4.0);
            line(surf, 7.0, 0.0, 3.0, 4.0);
            line(surf, -7.0, -5.0, -7.0, 5.0);
        }
        "check" => {
            line(surf, -6.0, 0.0, -2.0, 4.0);
            line(surf, -2.0, 4.0, 6.0, -4.0);
        }
        "calc" => {
            rect_outline(surf, -6.0, -8.0, 12.0, 16.0);
            rect_outline(surf, -3.0, -5.0, 6.0, 3.0);
            for ix in [-3.0f32, 0.0, 3.0] {
                for iy in [1.0f32, 4.0] {
                    let (x, y) = pt(ix - 0.5, iy);
                    surf.fill_rect(x, y, lw, lw, col);
                }
            }
        }
        "code" => {
            line(surf, -3.0, -5.0, -8.0, 0.0);
            line(surf, -8.0, 0.0, -3.0, 5.0);
            line(surf, 3.0, -5.0, 8.0, 0.0);
            line(surf, 8.0, 0.0, 3.0, 5.0);
            line(surf, 1.0, -7.0, -1.0, 7.0);
        }
        "sci" => {
            line(surf, -2.0, -7.0, 2.0, -7.0);
            line(surf, -1.0, -7.0, -1.0, -2.0);
            line(surf, 1.0, -7.0, 1.0, -2.0);
            line(surf, -1.0, -2.0, -6.0, 6.0);
            line(surf, 1.0, -2.0, 6.0, 6.0);
            line(surf, -6.0, 6.0, 6.0, 6.0);
            line(surf, -4.0, 2.0, 4.0, 2.0);
        }
        "trig" => {
            line(surf, -7.0, 6.0, 7.0, 6.0);
            line(surf, 7.0, 6.0, 7.0, -6.0);
            line(surf, -7.0, 6.0, 7.0, -6.0);
            line(surf, -3.0, 6.0, -3.0, 3.0);
        }
        "function" => {
            line(surf, -2.0, -6.0, -5.0, -6.0);
            line(surf, -5.0, -6.0, -5.0, 7.0);
            line(surf, -7.0, -1.0, -2.0, -1.0);
            line(surf, 1.0, -3.0, 6.0, 5.0);
            line(surf, 6.0, -3.0, 1.0, 5.0);
        }
        "layouts" => {
            rect_outline(surf, -8.0, -6.0, 5.0, 12.0);
            rect_outline(surf, -1.0, -6.0, 9.0, 12.0);
            line(surf, 2.0, -6.0, 2.0, 6.0);
        }
        "money" => {
            rect_outline(surf, -8.0, -5.0, 16.0, 10.0);
            draw_circle_outline(surf, cx, cy, (2.0 * scale).round() as i32, lw, col);
            line(surf, -6.0, -3.0, -5.0, -3.0);
            line(surf, 5.0, 3.0, 6.0, 3.0);
        }
        "ruler" => {
            rect_outline(surf, -8.0, -4.0, 16.0, 8.0);
            for ix in [-5.0f32, -1.0, 3.0] {
                line(surf, ix, -4.0, ix, 0.0);
            }
        }
        "info" => {
            let rad = (7.0 * scale).round() as i32;
            draw_circle_outline(surf, cx, cy, rad, lw, col);
            let (dx, dy) = pt(0.0, -3.5);
            surf.fill_rect(dx - lw / 2, dy - lw / 2, lw, lw, col);
            line(surf, 0.0, -1.0, 0.0, 4.0);
        }
        "sun" => {
            let rad = (3.5 * scale).round().max(2.0) as i32;
            draw_circle_outline(surf, cx, cy, rad, lw, col);
            // Cardinal rays
            line(surf, 0.0, -8.0, 0.0, -5.8);
            line(surf, 0.0, 5.8, 0.0, 8.0);
            line(surf, -8.0, 0.0, -5.8, 0.0);
            line(surf, 5.8, 0.0, 8.0, 0.0);
            // Diagonal rays
            line(surf, -5.6, -5.6, -4.1, -4.1);
            line(surf, 4.1, -4.1, 5.6, -5.6);
            line(surf, -5.6, 5.6, -4.1, 4.1);
            line(surf, 4.1, 4.1, 5.6, 5.6);
        }
        "moon" => {
            // Crisp hard-pixel crescent moon outline (outer circle clipped by offset inner circle)
            let t = lw.max(1) as f32;
            let r_out = 7.0 * scale;
            let r_cut = 6.2 * scale;
            let cut_dx = 3.2 * scale;
            let cut_dy = -2.6 * scale;
            let half = t * 0.52;
            let span = (r_out + t + 2.0).ceil() as i32;
            let bw = surf.width() as i32;
            let bh = surf.height() as i32;
            let stride = surf.width() as usize;
            let buf = surf.pixels_mut();
            for dy in -span..=span {
                let py = cy + dy;
                if py < 0 || py >= bh {
                    continue;
                }
                let fy = dy as f32;
                let cdy = fy - cut_dy;
                for dx in -span..=span {
                    let px_x = cx + dx;
                    if px_x < 0 || px_x >= bw {
                        continue;
                    }
                    let fx = dx as f32;
                    let cdx = fx - cut_dx;
                    let d_out = (fx * fx + fy * fy).sqrt();
                    let d_cut = (cdx * cdx + cdy * cdy).sqrt();
                    let on_outer = (d_out - r_out).abs() <= half && d_cut >= r_cut - half;
                    let on_inner = (d_cut - r_cut).abs() <= half && d_out <= r_out + half;
                    if on_outer || on_inner {
                        let off = ((py as usize) * stride + px_x as usize) * 4;
                        buf[off] = col.2;
                        buf[off + 1] = col.1;
                        buf[off + 2] = col.0;
                        buf[off + 3] = 255;
                    }
                }
            }
        }
        _ => {}
    }
}
