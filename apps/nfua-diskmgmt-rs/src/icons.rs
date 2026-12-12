//! Procedural HiDPI icons for Disk Management:
//! - Disk, volume (blue top bar), optical (cdrom), removable (USB)
//! - Padlock badge (standalone for DiskMap / locked buttons + bottom-right overlay for protected items)
//! - Modern toolbar micro-glyphs: open, resize, letter, mount, format, new volume, properties, usb, refresh
//! - Warning triangle, 3D usage pie chart, and sort arrow

use nfua_common_rs::shm_surface::ShmSurface;

use crate::palette::{Palette, Rgb};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveIconKind {
    Disk,
    Volume,
    CdRom,
    Removable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolGlyph {
    Open,
    Resize,
    Letter,
    Mount,
    Format,
    NewVol,
    Properties,
    Usb,
    Refresh,
}

fn lerp_rgb(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    (
        (a.0 as f32 + (b.0 as f32 - a.0 as f32) * t).round() as u8,
        (a.1 as f32 + (b.1 as f32 - a.1 as f32) * t).round() as u8,
        (a.2 as f32 + (b.2 as f32 - a.2 as f32) * t).round() as u8,
    )
}

fn set_px(surf: &mut ShmSurface, x: i32, y: i32, rgb: Rgb) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    if x < 0 || y < 0 || x >= w || y >= h {
        return;
    }
    let idx = ((y * w + x) * 4) as usize;
    let buf = surf.pixels_mut();
    buf[idx] = rgb.2;
    buf[idx + 1] = rgb.1;
    buf[idx + 2] = rgb.0;
    buf[idx + 3] = 255;
}

fn blend_px(surf: &mut ShmSurface, x: i32, y: i32, rgb: Rgb, alpha: f32) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    if x < 0 || y < 0 || x >= w || y >= h || alpha <= 0.01 {
        return;
    }
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u32;
    let inv = 255 - a;
    let idx = ((y * w + x) * 4) as usize;
    let buf = surf.pixels_mut();
    buf[idx] = ((rgb.2 as u32 * a + buf[idx] as u32 * inv + 127) / 255) as u8;
    buf[idx + 1] = ((rgb.1 as u32 * a + buf[idx + 1] as u32 * inv + 127) / 255) as u8;
    buf[idx + 2] = ((rgb.0 as u32 * a + buf[idx + 2] as u32 * inv + 127) / 255) as u8;
    buf[idx + 3] = 255;
}

fn fill_grad_rect(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, top: Rgb, bot: Rgb) {
    if w <= 0 || h <= 0 {
        return;
    }
    for dy in 0..h {
        let t = if h > 1 {
            dy as f32 / (h - 1) as f32
        } else {
            0.0
        };
        let c = lerp_rgb(top, bot, t);
        surf.fill_rect(x, y + dy, w, 1, c);
    }
}

fn rmax(v: f32, lo: i32) -> i32 {
    (v.round() as i32).max(lo)
}

fn draw_drive_body(surf: &mut ShmSurface, ox: i32, oy: i32, size: i32, y_grid: f32, h_grid: f32) {
    let sc = size as f32 / 16.0;
    let rx = ox + (0.9 * sc).round() as i32;
    let ry = oy + (y_grid * sc).round() as i32;
    let rw = rmax(14.2 * sc, 4);
    let rh = rmax(h_grid * sc, 4);
    let lw = rmax(0.8 * sc, 1);

    fill_grad_rect(surf, rx, ry, rw, rh, (0xe4, 0xe7, 0xea), (0x9a, 0xa3, 0xad));
    surf.stroke_rect(rx, ry, rw, rh, lw, (0x5d, 0x66, 0x70));

    // Dark front bezel strip
    let bx = ox + (1.6 * sc).round() as i32;
    let by = oy + ((y_grid + h_grid - 2.8) * sc).round() as i32;
    let bw = rmax(12.8 * sc, 2);
    let bh = rmax(2.0 * sc, 2);
    surf.fill_rect(bx, by, bw, bh, (0x5d, 0x66, 0x70));

    // Green activity LED
    let lx = ox + (11.6 * sc).round() as i32;
    let ly = oy + ((y_grid + h_grid - 2.3) * sc).round() as i32;
    let lw2 = rmax(1.8 * sc, 2);
    let lh2 = rmax(1.0 * sc, 1);
    surf.fill_rect(lx, ly, lw2, lh2, (0x57, 0xd3, 0x64));
}

pub fn draw_padlock(surf: &mut ShmSurface, ox: i32, oy: i32, size: i32) {
    let sc = size as f32 / 16.0;
    let gold: Rgb = (0xf5, 0xc3, 0x44);
    let brown: Rgb = (0x78, 0x52, 0x05);
    let stroke = rmax(1.0 * sc, 1);

    // Shackle arch
    let cx = ox as f32 + 8.0 * sc;
    let cy = oy as f32 + 6.8 * sc;
    let rx = 3.2 * sc;
    let ry = 4.6 * sc;
    let thickness = (1.5 * sc).max(1.0);
    let min_x = (cx - rx - thickness).floor() as i32;
    let max_x = (cx + rx + thickness).ceil() as i32;
    let min_y = (cy - ry - thickness).floor() as i32;
    let max_y = (cy + 1.0).ceil() as i32;
    for py in min_y..=max_y {
        for px in min_x..=max_x {
            let nx = (px as f32 + 0.5 - cx) / rx.max(1.0);
            let ny = (py as f32 + 0.5 - cy) / ry.max(1.0);
            let dist = (nx * nx + ny * ny).sqrt();
            let half_t = thickness / (2.0 * rx.min(ry).max(1.0));
            if (dist - 1.0).abs() <= half_t {
                set_px(surf, px, py, brown);
            }
        }
    }

    // Padlock body
    let bx = ox + (2.5 * sc).round() as i32;
    let by = oy + (7.0 * sc).round() as i32;
    let bw = rmax(11.0 * sc, 4);
    let bh = rmax(8.5 * sc, 4);
    surf.fill_rect(bx, by, bw, bh, gold);
    surf.stroke_rect(bx, by, bw, bh, stroke, brown);

    // Keyhole slot
    let kx = ox + (7.2 * sc).round() as i32;
    let ky = oy + (9.6 * sc).round() as i32;
    let kw = rmax(1.6 * sc, 1);
    let kh = rmax(3.2 * sc, 2);
    surf.fill_rect(kx, ky, kw, kh, brown);
}

pub fn draw_drive_icon(
    surf: &mut ShmSurface,
    ox: i32,
    oy: i32,
    size: i32,
    kind: DriveIconKind,
    locked: bool,
) {
    let sc = size as f32 / 16.0;
    match kind {
        DriveIconKind::Disk => {
            draw_drive_body(surf, ox, oy, size, 4.5, 7.5);
        }
        DriveIconKind::Volume => {
            draw_drive_body(surf, ox, oy, size, 5.5, 7.0);
            let bx = ox + (2.4 * sc).round() as i32;
            let by = oy + (3.0 * sc).round() as i32;
            let bw = rmax(11.2 * sc, 3);
            let bh = rmax(1.6 * sc, 2);
            surf.fill_rect(bx, by, bw, bh, (0x3b, 0x82, 0xf6));
        }
        DriveIconKind::CdRom => {
            draw_drive_body(surf, ox, oy, size, 6.5, 6.5);
            let bx = ox + (2.5 * sc).round() as i32;
            let by = oy + (8.2 * sc).round() as i32;
            let bw = rmax(8.0 * sc, 3);
            let bh = rmax(1.2 * sc, 2);
            surf.fill_rect(bx, by, bw, bh, (0x3b, 0x3f, 0x45));
        }
        DriveIconKind::Removable => {
            let ux = ox + (4.5 * sc).round() as i32;
            let uy = oy + (1.0 * sc).round() as i32;
            let uw = rmax(7.0 * sc, 3);
            let uh = rmax(6.0 * sc, 3);
            surf.fill_rect(ux, uy, uw, uh, (0xc9, 0xce, 0xd4));
            surf.stroke_rect(ux, uy, uw, uh, rmax(0.8 * sc, 1), (0x5d, 0x66, 0x70));
            draw_drive_body(surf, ox, oy, size, 6.0, 8.0);
        }
    }
    if locked {
        let badge = rmax(size as f32 * 0.52, 8);
        draw_padlock(surf, ox + size - badge, oy + size - badge, badge);
    }
}

fn fill_polygon(surf: &mut ShmSurface, pts: &[(f32, f32)], ox: i32, oy: i32, sc: f32, rgb: Rgb) {
    if pts.len() < 3 {
        return;
    }
    let scaled: Vec<(f32, f32)> = pts
        .iter()
        .map(|&(x, y)| (ox as f32 + x * sc, oy as f32 + y * sc))
        .collect();
    let min_y = scaled
        .iter()
        .map(|p| p.1)
        .fold(f32::INFINITY, f32::min)
        .floor() as i32;
    let max_y = scaled
        .iter()
        .map(|p| p.1)
        .fold(f32::NEG_INFINITY, f32::max)
        .ceil() as i32;

    let mut xs = Vec::with_capacity(scaled.len());
    for py in min_y..=max_y {
        let y = py as f32 + 0.5;
        xs.clear();
        let n = scaled.len();
        for i in 0..n {
            let (x1, y1) = scaled[i];
            let (x2, y2) = scaled[(i + 1) % n];
            if (y1 <= y && y2 > y) || (y2 <= y && y1 > y) {
                let t = (y - y1) / (y2 - y1);
                xs.push(x1 + t * (x2 - x1));
            }
        }
        xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        for pair in xs.as_chunks::<2>().0 {
            let x0 = pair[0].round() as i32;
            let x1 = pair[1].round() as i32;
            if x1 > x0 {
                surf.fill_rect(x0, py, x1 - x0, 1, rgb);
            }
        }
    }
}

/// Draw crisp vector micro-glyphs for the modern contextual toolbar pills.
#[allow(clippy::too_many_arguments)]
pub fn draw_tool_glyph(
    surf: &mut ShmSurface,
    ox: i32,
    oy: i32,
    size: i32,
    glyph: ToolGlyph,
    enabled: bool,
    on_accent: bool,
    pal: &Palette,
) {
    let sc = size as f32 / 16.0;
    let col = if on_accent {
        pal.on_accent
    } else if enabled {
        pal.glyph
    } else {
        pal.glyph_off
    };
    let blue = if on_accent {
        pal.on_accent
    } else if enabled {
        pal.glyph_blue
    } else {
        pal.glyph_blue_off
    };
    let lw = rmax(1.25 * sc, 1);

    match glyph {
        ToolGlyph::Open => {
            // Folder outline with tab
            let fx = ox + (1.5 * sc).round() as i32;
            let fy = oy + (4.2 * sc).round() as i32;
            let fw = rmax(13.0 * sc, 5);
            let fh = rmax(9.2 * sc, 4);
            let tab_w = rmax(5.5 * sc, 3);
            let tab_h = rmax(2.2 * sc, 1);
            surf.fill_rect(fx, fy - tab_h, tab_w, tab_h + lw, col);
            surf.stroke_rect(fx, fy, fw, fh, lw, col);
        }
        ToolGlyph::Resize => {
            // Left-right resize double arrow
            let bar_y = oy + (7.2 * sc).round() as i32;
            let bar_h = rmax(1.6 * sc, 1);
            surf.fill_rect(
                ox + (4.2 * sc).round() as i32,
                bar_y,
                rmax(7.6 * sc, 3),
                bar_h,
                blue,
            );
            let left_arr = [(1.2, 8.0), (5.2, 4.2), (5.2, 11.8)];
            let right_arr = [(14.8, 8.0), (10.8, 4.2), (10.8, 11.8)];
            fill_polygon(surf, &left_arr, ox, oy, sc, blue);
            fill_polygon(surf, &right_arr, ox, oy, sc, blue);
        }
        ToolGlyph::Letter => {
            // Small tag / drive letter box
            let bx = ox + (2.0 * sc).round() as i32;
            let by = oy + (3.0 * sc).round() as i32;
            let bw = rmax(12.0 * sc, 5);
            let bh = rmax(10.0 * sc, 5);
            surf.stroke_rect(bx, by, bw, bh, lw, col);
            // Letter bar + colon dots
            surf.fill_rect(
                ox + (4.8 * sc).round() as i32,
                oy + (5.5 * sc).round() as i32,
                lw,
                rmax(5.0 * sc, 3),
                col,
            );
            surf.fill_rect(
                ox + (4.8 * sc).round() as i32,
                oy + (5.5 * sc).round() as i32,
                rmax(3.6 * sc, 2),
                lw,
                col,
            );
            surf.fill_rect(
                ox + (4.8 * sc).round() as i32,
                oy + (9.5 * sc).round() as i32,
                rmax(3.6 * sc, 2),
                lw,
                col,
            );
            let dx = ox + (10.2 * sc).round() as i32;
            surf.fill_rect(dx, oy + (6.2 * sc).round() as i32, lw, lw, col);
            surf.fill_rect(dx, oy + (9.0 * sc).round() as i32, lw, lw, col);
        }
        ToolGlyph::Mount => {
            // Eject / mount triangle + base bar
            let tri = [(8.0, 2.5), (13.5, 9.2), (2.5, 9.2)];
            fill_polygon(surf, &tri, ox, oy, sc, col);
            surf.fill_rect(
                ox + (2.5 * sc).round() as i32,
                oy + (11.2 * sc).round() as i32,
                rmax(11.0 * sc, 4),
                rmax(2.0 * sc, 2),
                col,
            );
        }
        ToolGlyph::Format => {
            // Disk platter / clean sweep icon
            let bx = ox + (2.2 * sc).round() as i32;
            let by = oy + (2.5 * sc).round() as i32;
            let bw = rmax(11.6 * sc, 5);
            let bh = rmax(11.0 * sc, 5);
            surf.stroke_rect(bx, by, bw, bh, lw, col);
            surf.fill_rect(
                ox + (4.5 * sc).round() as i32,
                oy + (5.8 * sc).round() as i32,
                rmax(7.0 * sc, 3),
                lw,
                col,
            );
            surf.fill_rect(
                ox + (4.5 * sc).round() as i32,
                oy + (9.0 * sc).round() as i32,
                rmax(4.8 * sc, 2),
                lw,
                col,
            );
        }
        ToolGlyph::NewVol => {
            // Crisp plus icon
            let thick = rmax(2.0 * sc, 2);
            let cx = ox + (size - thick) / 2;
            let cy = oy + (size - thick) / 2;
            let pad = rmax(2.5 * sc, 2);
            surf.fill_rect(ox + pad, cy, (size - pad * 2).max(4), thick, blue);
            surf.fill_rect(cx, oy + pad, thick, (size - pad * 2).max(4), blue);
        }
        ToolGlyph::Properties => {
            // Info card / lines
            let x = ox + (2.2 * sc).round() as i32;
            let y = oy + (2.0 * sc).round() as i32;
            let w = rmax(11.6 * sc, 4);
            let h = rmax(12.0 * sc, 4);
            surf.stroke_rect(x, y, w, h, lw, col);
            for (i, &line_w) in [7.0f32, 5.5, 7.0].iter().enumerate() {
                let lx = ox + (4.4 * sc).round() as i32;
                let ly = oy + ((4.8 + i as f32 * 2.8) * sc).round() as i32;
                surf.fill_rect(lx, ly, rmax(line_w * sc, 2), lw, col);
            }
        }
        ToolGlyph::Usb => {
            // USB flash stick outline
            let ux = ox + (5.2 * sc).round() as i32;
            let uy = oy + (1.5 * sc).round() as i32;
            let uw = rmax(5.6 * sc, 3);
            let uh = rmax(4.0 * sc, 2);
            surf.stroke_rect(ux, uy, uw, uh, lw, col);
            let bx = ox + (3.6 * sc).round() as i32;
            let by = oy + (5.2 * sc).round() as i32;
            let bw = rmax(8.8 * sc, 4);
            let bh = rmax(9.2 * sc, 4);
            surf.stroke_rect(bx, by, bw, bh, lw, col);
            surf.fill_rect(
                ox + (6.4 * sc).round() as i32,
                oy + (8.4 * sc).round() as i32,
                rmax(3.2 * sc, 2),
                rmax(2.6 * sc, 2),
                blue,
            );
        }
        ToolGlyph::Refresh => {
            // Circular arc + arrow head
            let cx = ox as f32 + 8.0 * sc;
            let cy = oy as f32 + 8.0 * sc;
            let r = 5.4 * sc;
            let thick = (1.5 * sc).max(1.4);
            let min_x = (cx - r - thick).floor() as i32;
            let max_x = (cx + r + thick).ceil() as i32;
            let min_y = (cy - r - thick).floor() as i32;
            let max_y = (cy + r + thick).ceil() as i32;
            for py in min_y..=max_y {
                for px in min_x..=max_x {
                    let dx = px as f32 + 0.5 - cx;
                    let dy = -(py as f32 + 0.5 - cy);
                    let d = ((dx * dx + dy * dy).sqrt() - r).abs();
                    if d <= thick * 0.5 + 0.6 {
                        let mut ang = dy.atan2(dx).to_degrees();
                        if ang < 0.0 {
                            ang += 360.0;
                        }
                        if !(10.0..=62.0).contains(&ang) {
                            let a = if d <= thick * 0.5 {
                                1.0
                            } else {
                                1.0 - (d - thick * 0.5) / 0.6
                            };
                            blend_px(surf, px, py, blue, a);
                        }
                    }
                }
            }
            let pts = [(9.2, 0.8), (13.6, 3.4), (9.4, 6.2)];
            fill_polygon(surf, &pts, ox, oy, sc, blue);
        }
    }
}

/// Draw a yellow warning triangle icon (used in Tier B danger band & Tier C dialogs).
pub fn draw_warning_triangle(surf: &mut ShmSurface, ox: i32, oy: i32, size: i32) {
    let sc = size as f32 / 16.0;
    let pts = [(8.0, 1.2), (14.8, 14.2), (1.2, 14.2)];
    fill_polygon(surf, &pts, ox, oy, sc, (0xfc, 0xd1, 0x16));
    let ex = ox + (7.3 * sc).round() as i32;
    let ew = rmax(1.5 * sc, 2);
    surf.fill_rect(
        ex,
        oy + (5.2 * sc).round() as i32,
        ew,
        rmax(4.8 * sc, 3),
        (0x1a, 0x1a, 0x1a),
    );
    surf.fill_rect(
        ex,
        oy + (11.2 * sc).round() as i32,
        ew,
        rmax(1.6 * sc, 2),
        (0x1a, 0x1a, 0x1a),
    );
}

/// Draw a flat 3D pie chart for Volume Properties.
#[allow(clippy::too_many_arguments)]
pub fn draw_usage_pie(
    surf: &mut ShmSurface,
    ox: i32,
    oy: i32,
    w: i32,
    h: i32,
    depth: i32,
    used: u64,
    free: u64,
    pal: &Palette,
) {
    let total = used.saturating_add(free).max(1) as f64;
    let frac = (used as f64 / total).clamp(0.0, 1.0);
    let sweep_rad = frac * std::f64::consts::TAU;

    let rx = (w as f64) * 0.5;
    let ry = ((h - depth).max(8) as f64) * 0.5;
    let cx = ox as f64 + rx;
    let cy = oy as f64 + ry;

    let rim_col: Rgb = (
        (pal.pie_free.0 as f32 * 0.78) as u8,
        (pal.pie_free.1 as f32 * 0.78) as u8,
        (pal.pie_free.2 as f32 * 0.78) as u8,
    );
    let rim_used: Rgb = (
        (pal.pie_used.0 as f32 * 0.72) as u8,
        (pal.pie_used.1 as f32 * 0.72) as u8,
        (pal.pie_used.2 as f32 * 0.72) as u8,
    );

    // 3D rim extrude
    for d in (1..=depth).rev() {
        let cy_d = cy + d as f64;
        for py in (cy_d - ry).floor() as i32..=(cy_d + ry).ceil() as i32 {
            for px in (cx - rx).floor() as i32..=(cx + rx).ceil() as i32 {
                let nx = (px as f64 + 0.5 - cx) / rx;
                let ny = (py as f64 + 0.5 - cy_d) / ry;
                let r2 = nx * nx + ny * ny;
                if r2 <= 1.0 {
                    let mut ang = (ny.atan2(nx) + std::f64::consts::FRAC_PI_2)
                        .rem_euclid(std::f64::consts::TAU);
                    if ang < 0.0 {
                        ang += std::f64::consts::TAU;
                    }
                    let c = if d == depth && r2 > 0.90 {
                        pal.pie_line
                    } else if used > 0 && ang <= sweep_rad && ny > 0.0 {
                        rim_used
                    } else {
                        rim_col
                    };
                    set_px(surf, px, py, c);
                }
            }
        }
    }

    // Top ellipse
    for py in (cy - ry - 1.0).floor() as i32..=(cy + ry + 1.0).ceil() as i32 {
        for px in (cx - rx - 1.0).floor() as i32..=(cx + rx + 1.0).ceil() as i32 {
            let nx = (px as f64 + 0.5 - cx) / rx;
            let ny = (py as f64 + 0.5 - cy) / ry;
            let dist = (nx * nx + ny * ny).sqrt();
            if dist <= 1.0 {
                let border = (1.0 - dist) * rx.min(ry);
                if border <= 1.2 {
                    set_px(surf, px, py, pal.pie_line);
                } else {
                    let ang = (ny.atan2(nx) + std::f64::consts::FRAC_PI_2)
                        .rem_euclid(std::f64::consts::TAU);
                    let col = if used > 0 && ang <= sweep_rad {
                        pal.pie_used
                    } else {
                        pal.pie_free
                    };
                    set_px(surf, px, py, col);
                }
            }
        }
    }
}

/// Draw a small sort indicator triangle (ascending = down, descending = up).
pub fn draw_sort_arrow(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    scale: f32,
    ascending: bool,
    rgb: Rgb,
) {
    let h = (3.5 * scale).round().max(3.0) as i32;
    for row in 0..h {
        let w = if ascending {
            1 + (h - 1 - row) * 2
        } else {
            1 + row * 2
        };
        let x0 = cx - w / 2;
        let y0 = cy - h / 2 + row;
        surf.fill_rect(x0, y0, w, 1, rgb);
    }
}
