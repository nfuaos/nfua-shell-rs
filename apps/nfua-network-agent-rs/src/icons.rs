//! Pixel-exact vector network icons matching the NFUA OS Tray-Net SVG geometries (`32x32` viewBox).
//!
//! Rendered directly into `tiny_skia::Pixmap` and alpha-composited onto `ShmSurface` at any
//! HiDPI pixel size with zero disk I/O and zero resident cache overhead when hidden.

use nfua_common_rs::shm_surface::ShmSurface;
use tiny_skia::{
    FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Rect, Stroke, Transform,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetIcon {
    Wired,
    WiredWarn,
    Disconnected,
    Wifi { bars: u8, locked: bool, warn: bool },
    Airplane,
    Vpn { active: bool },
}

fn blit_pixmap(surf: &mut ShmSurface, pm: &Pixmap, x: i32, y: i32) {
    let pw = pm.width() as i32;
    let ph = pm.height() as i32;
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let src = pm.data();
    let dst = surf.pixels_mut();

    for iy in 0..ph {
        let dy = y + iy;
        if dy < 0 || dy >= sh {
            continue;
        }
        for ix in 0..pw {
            let dx = x + ix;
            if dx < 0 || dx >= sw {
                continue;
            }
            let soff = ((iy * pw + ix) as usize) * 4;
            let a = src[soff + 3] as u32;
            if a == 0 {
                continue;
            }
            let doff = ((dy * sw + dx) as usize) * 4;
            if a == 255 {
                dst[doff] = src[soff + 2];
                dst[doff + 1] = src[soff + 1];
                dst[doff + 2] = src[soff];
                dst[doff + 3] = 255;
            } else {
                let inv = 255 - a;
                // tiny-skia pixmap is premultiplied RGBA
                dst[doff] =
                    (src[soff + 2] as u32 + (dst[doff] as u32 * inv + 127) / 255).min(255) as u8;
                dst[doff + 1] =
                    (src[soff + 1] as u32 + (dst[doff + 1] as u32 * inv + 127) / 255).min(255)
                        as u8;
                dst[doff + 2] =
                    (src[soff] as u32 + (dst[doff + 2] as u32 * inv + 127) / 255).min(255) as u8;
                dst[doff + 3] = 255;
            }
        }
    }
}

fn make_paint(rgb: (u8, u8, u8), alpha: u8) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color_rgba8(rgb.0, rgb.1, rgb.2, alpha);
    p.anti_alias = true;
    p
}

fn add_line(pb: &mut PathBuilder, x1: f32, y1: f32, x2: f32, y2: f32) {
    pb.move_to(x1, y1);
    pb.line_to(x2, y2);
}

fn draw_circle(pm: &mut Pixmap, cx: f32, cy: f32, r: f32, paint: &Paint, tf: Transform) {
    if let Some(p) = PathBuilder::from_circle(cx, cy, r) {
        pm.fill_path(&p, paint, FillRule::Winding, tf, None);
    }
}

fn stroke_circle(
    pm: &mut Pixmap,
    cx: f32,
    cy: f32,
    r: f32,
    paint: &Paint,
    stroke: &Stroke,
    tf: Transform,
) {
    if let Some(p) = PathBuilder::from_circle(cx, cy, r) {
        pm.stroke_path(&p, paint, stroke, tf, None);
    }
}

fn draw_wired_base(pm: &mut Pixmap, ink: (u8, u8, u8), variant: u8, tf: Transform) {
    // variant: 0 = wired, 1 = wired-warn, 2 = disconnected
    let paint = make_paint(ink, 255);
    let st = Stroke {
        width: 1.8,
        line_cap: LineCap::Butt,
        line_join: LineJoin::Miter,
        ..Default::default()
    };

    let mut pb = PathBuilder::new();
    pb.move_to(10.4, 12.8);
    pb.line_to(10.4, 4.8);
    pb.line_to(28.4, 4.8);
    match variant {
        0 => {
            pb.line_to(28.4, 19.2);
            pb.line_to(15.0, 19.2);
        }
        1 => {
            pb.line_to(28.4, 18.4);
            add_line(&mut pb, 15.0, 19.2, 23.2, 19.2);
        }
        _ => {
            pb.line_to(28.4, 18.2);
            add_line(&mut pb, 15.0, 19.2, 22.4, 19.2);
        }
    }
    add_line(&mut pb, 19.4, 19.2, 19.4, 24.2);
    let stand_x2 = match variant {
        0 => 23.2,
        1 => 20.6,
        _ => 19.6,
    };
    add_line(&mut pb, 15.6, 24.2, stand_x2, 24.2);
    // RJ45 plug rectangle + cable
    if let Some(r) = Rect::from_xywh(3.6, 15.2, 8.0, 8.4) {
        pb.push_rect(r);
    }
    add_line(&mut pb, 7.6, 23.6, 7.6, 28.0);
    if let Some(path) = pb.finish() {
        pm.stroke_path(&path, &paint, &st, tf, None);
    }

    // RJ45 pins (stroke-width 1.3)
    let mut pins = PathBuilder::new();
    add_line(&mut pins, 6.3, 15.2, 6.3, 18.2);
    add_line(&mut pins, 8.9, 15.2, 8.9, 18.2);
    let pin_st = Stroke {
        width: 1.3,
        line_cap: LineCap::Butt,
        ..Default::default()
    };
    if let Some(path) = pins.finish() {
        pm.stroke_path(&path, &paint, &pin_st, tf, None);
    }

    if variant == 1 {
        // Amber alert triangle
        let mut tri = PathBuilder::new();
        tri.move_to(25.0, 18.0);
        tri.line_to(30.8, 29.0);
        tri.line_to(19.2, 29.0);
        tri.close();
        if let Some(p) = tri.finish() {
            pm.fill_path(&p, &make_paint((0xf5, 0x9e, 0x0b), 255), FillRule::Winding, tf, None);
            let bst = Stroke {
                width: 0.7,
                line_join: LineJoin::Miter,
                ..Default::default()
            };
            pm.stroke_path(&p, &make_paint((0x78, 0x35, 0x0f), 255), &bst, tf, None);
        }
        let dark = make_paint((0x0f, 0x17, 0x2a), 255);
        let mut ex = PathBuilder::new();
        add_line(&mut ex, 25.0, 21.4, 25.0, 25.0);
        if let Some(p) = ex.finish() {
            let est = Stroke {
                width: 1.6,
                line_cap: LineCap::Butt,
                ..Default::default()
            };
            pm.stroke_path(&p, &dark, &est, tf, None);
        }
        if let Some(r) = Rect::from_xywh(24.2, 26.1, 1.6, 1.6) {
            pm.fill_path(&PathBuilder::from_rect(r), &dark, FillRule::Winding, tf, None);
        }
    } else if variant == 2 {
        // Red circle + white X
        draw_circle(pm, 25.0, 24.2, 5.2, &make_paint((0xef, 0x44, 0x44), 255), tf);
        stroke_circle(
            pm,
            25.0,
            24.2,
            5.2,
            &make_paint((0x7f, 0x1d, 0x1d), 255),
            &Stroke {
                width: 0.7,
                ..Default::default()
            },
            tf,
        );
        let mut xpb = PathBuilder::new();
        add_line(&mut xpb, 22.6, 21.8, 27.4, 26.6);
        add_line(&mut xpb, 27.4, 21.8, 22.6, 26.6);
        if let Some(p) = xpb.finish() {
            pm.stroke_path(
                &p,
                &make_paint((255, 255, 255), 255),
                &Stroke {
                    width: 1.75,
                    line_cap: LineCap::Butt,
                    ..Default::default()
                },
                tf,
                None,
            );
        }
    }
}

fn draw_wifi_icon(pm: &mut Pixmap, ink: (u8, u8, u8), bars: u8, locked: bool, warn: bool, tf: Transform) {
    let cx = if locked || warn { 14.4_f32 } else { 16.0_f32 };
    let cy = 26.0_f32;
    let dot_alpha = if bars == 0 { 72u8 } else { 255u8 };
    draw_circle(pm, cx, cy, 1.9, &make_paint(ink, dot_alpha), tf);

    let radii = [4.8_f32, 9.2_f32, 13.6_f32, 18.0_f32];
    let st = Stroke {
        width: 2.1,
        line_cap: LineCap::Butt,
        ..Default::default()
    };
    let a0 = (-135.0_f32).to_radians();
    let a1 = (-45.0_f32).to_radians();
    for (idx, &rad) in radii.iter().enumerate() {
        let lit = (idx as u8) < bars;
        let alpha = if lit { 255u8 } else { 72u8 };
        let mut pb = PathBuilder::new();
        let steps = 20;
        for i in 0..=steps {
            let a = a0 + (a1 - a0) * (i as f32 / steps as f32);
            let px = cx + rad * a.cos();
            let py = cy + rad * a.sin();
            if i == 0 {
                pb.move_to(px, py);
            } else {
                pb.line_to(px, py);
            }
        }
        if let Some(p) = pb.finish() {
            pm.stroke_path(&p, &make_paint(ink, alpha), &st, tf, None);
        }
    }

    if locked {
        // Exact padlock body with even-odd transparent keyhole cutout
        let mut pb = PathBuilder::new();
        if let Some(body) = Rect::from_xywh(20.4, 21.2, 9.2, 7.6) {
            pb.push_rect(body);
        }
        if let Some(hole) = Rect::from_xywh(24.1, 23.8, 1.8, 2.8) {
            pb.push_rect(hole);
        }
        if let Some(p) = pb.finish() {
            pm.fill_path(&p, &make_paint(ink, 255), FillRule::EvenOdd, tf, None);
        }
        // Shackle
        let mut sh = PathBuilder::new();
        sh.move_to(22.4, 21.2);
        sh.line_to(22.4, 18.0);
        sh.line_to(23.8, 16.6);
        sh.line_to(26.2, 16.6);
        sh.line_to(27.6, 18.0);
        sh.line_to(27.6, 21.2);
        if let Some(p) = sh.finish() {
            pm.stroke_path(
                &p,
                &make_paint(ink, 255),
                &Stroke {
                    width: 1.65,
                    line_cap: LineCap::Butt,
                    line_join: LineJoin::Miter,
                    ..Default::default()
                },
                tf,
                None,
            );
        }
    } else if warn {
        let mut tri = PathBuilder::new();
        tri.move_to(24.2, 17.2);
        tri.line_to(30.8, 29.0);
        tri.line_to(17.6, 29.0);
        tri.close();
        if let Some(p) = tri.finish() {
            pm.fill_path(&p, &make_paint((0xf5, 0x9e, 0x0b), 255), FillRule::Winding, tf, None);
            pm.stroke_path(
                &p,
                &make_paint((0x78, 0x35, 0x0f), 255),
                &Stroke {
                    width: 0.7,
                    line_join: LineJoin::Miter,
                    ..Default::default()
                },
                tf,
                None,
            );
        }
        let dark = make_paint((0x0f, 0x17, 0x2a), 255);
        let mut ex = PathBuilder::new();
        add_line(&mut ex, 24.2, 20.8, 24.2, 24.8);
        if let Some(p) = ex.finish() {
            pm.stroke_path(
                &p,
                &dark,
                &Stroke {
                    width: 1.7,
                    line_cap: LineCap::Butt,
                    ..Default::default()
                },
                tf,
                None,
            );
        }
        if let Some(r) = Rect::from_xywh(23.3, 26.0, 1.8, 1.8) {
            pm.fill_path(&PathBuilder::from_rect(r), &dark, FillRule::Winding, tf, None);
        }
    }
}

fn draw_airplane_icon(pm: &mut Pixmap, ink: (u8, u8, u8), tf: Transform) {
    let pts = [
        (16.0, 3.2),
        (18.0, 9.8),
        (28.4, 17.8),
        (28.4, 20.8),
        (18.0, 16.4),
        (17.6, 23.8),
        (21.6, 26.8),
        (21.6, 28.8),
        (16.0, 27.0),
        (10.4, 28.8),
        (10.4, 26.8),
        (14.4, 23.8),
        (14.0, 16.4),
        (3.6, 20.8),
        (3.6, 17.8),
        (14.0, 9.8),
    ];
    let mut pb = PathBuilder::new();
    for (i, &(x, y)) in pts.iter().enumerate() {
        if i == 0 {
            pb.move_to(x, y);
        } else {
            pb.line_to(x, y);
        }
    }
    pb.close();
    if let Some(p) = pb.finish() {
        pm.fill_path(&p, &make_paint(ink, 255), FillRule::Winding, tf, None);
    }
}

fn draw_vpn_shield_icon(pm: &mut Pixmap, active: bool, light: bool, tf: Transform) {
    let pad = 32.0 * 0.14;
    let cx = 16.0;
    let mut pb = PathBuilder::new();
    pb.move_to(cx, pad);
    pb.line_to(32.0 - pad, pad + 32.0 * 0.14);
    pb.cubic_to(
        32.0 - pad,
        32.0 * 0.62,
        cx + 32.0 * 0.18,
        32.0 * 0.84,
        cx,
        32.0 - pad,
    );
    pb.cubic_to(
        cx - 32.0 * 0.18,
        32.0 * 0.84,
        pad,
        32.0 * 0.62,
        pad,
        pad + 32.0 * 0.14,
    );
    pb.close();
    if let Some(p) = pb.finish() {
        if active {
            let col = if light {
                (0x18, 0x80, 0x48)
            } else {
                (0x3b, 0xb2, 0xff)
            };
            pm.fill_path(&p, &make_paint(col, 255), FillRule::Winding, tf, None);
        } else {
            let col = if light { (0x1a, 0x1a, 0x1a) } else { (255, 255, 255) };
            pm.stroke_path(
                &p,
                &make_paint(col, 217),
                &Stroke {
                    width: 2.8,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    ..Default::default()
                },
                tf,
                None,
            );
        }
    }
}

pub fn draw_net_icon(
    surf: &mut ShmSurface,
    icon: NetIcon,
    x: i32,
    y: i32,
    size_px: i32,
    ink: (u8, u8, u8),
    light: bool,
) {
    let sz = size_px.max(4) as u32;
    let Some(mut pm) = Pixmap::new(sz, sz) else {
        return;
    };
    let s = sz as f32 / 32.0;
    let tf = Transform::from_scale(s, s);
    match icon {
        NetIcon::Wired => draw_wired_base(&mut pm, ink, 0, tf),
        NetIcon::WiredWarn => draw_wired_base(&mut pm, ink, 1, tf),
        NetIcon::Disconnected => draw_wired_base(&mut pm, ink, 2, tf),
        NetIcon::Wifi { bars, locked, warn } => draw_wifi_icon(&mut pm, ink, bars, locked, warn, tf),
        NetIcon::Airplane => draw_airplane_icon(&mut pm, ink, tf),
        NetIcon::Vpn { active } => draw_vpn_shield_icon(&mut pm, active, light, tf),
    }
    blit_pixmap(surf, &pm, x, y);
}

/// Crisp eye icon for password reveal button (matches `network.show-key` / `agent-wifi-retry-*.png`).
pub fn draw_eye_icon(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    size_px: i32,
    ink: (u8, u8, u8),
    revealed: bool,
) {
    let sz = size_px.max(8) as u32;
    let Some(mut pm) = Pixmap::new(sz, sz) else {
        return;
    };
    let s = sz as f32 / 24.0;
    let tf = Transform::from_scale(s, s);
    let paint = make_paint(ink, 255);
    let st = Stroke {
        width: 1.9,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    };

    // Upper eyelid arch (matches fluent:eye in agent-wifi-retry-*.png)
    let mut arch = PathBuilder::new();
    arch.move_to(3.0, 12.5);
    arch.quad_to(12.0, 3.8, 21.0, 12.5);
    if revealed {
        arch.quad_to(12.0, 21.2, 3.0, 12.5);
    }
    if let Some(p) = arch.finish() {
        pm.stroke_path(&p, &paint, &st, tf, None);
    }

    // Pupil circle
    stroke_circle(&mut pm, 12.0, 13.0, 2.7, &paint, &st, tf);
    if revealed {
        draw_circle(&mut pm, 12.0, 13.0, 1.3, &paint, tf);
    }

    blit_pixmap(surf, &pm, x, y);
}

/// Crisp NFUA checkbox (blue accent fill + white checkmark when checked, matching `agent-wifi-retry-*.png`).
pub fn draw_checkbox(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    size_px: i32,
    checked: bool,
    enabled: bool,
    accent: (u8, u8, u8),
    light: bool,
) {
    let sz = size_px.max(10);
    let border_t = (sz / 14).max(1);
    if checked {
        let fill = if enabled {
            accent
        } else if light {
            (175, 175, 175)
        } else {
            (95, 95, 95)
        };
        surf.fill_rect(x, y, sz, sz, fill);
        let Some(mut pm) = Pixmap::new(sz as u32, sz as u32) else {
            return;
        };
        let s = sz as f32 / 16.0;
        let tf = Transform::from_scale(s, s);
        let mut pb = PathBuilder::new();
        pb.move_to(3.2, 8.2);
        pb.line_to(6.6, 11.6);
        pb.line_to(12.8, 4.6);
        let tick_ink = nfua_common_rs::theme::contrast_ink(fill);
        if let Some(p) = pb.finish() {
            pm.stroke_path(
                &p,
                &make_paint(tick_ink, 255),
                &Stroke {
                    width: 2.0,
                    line_cap: LineCap::Butt,
                    line_join: LineJoin::Miter,
                    ..Default::default()
                },
                tf,
                None,
            );
        }
        blit_pixmap(surf, &pm, x, y);
    } else {
        let fill = if light { (255, 255, 255) } else { (32, 32, 32) };
        let border = if !enabled {
            if light { (160, 160, 160) } else { (90, 90, 90) }
        } else if light {
            (100, 100, 100)
        } else {
            (168, 168, 168)
        };
        surf.fill_rect(x, y, sz, sz, fill);
        surf.stroke_rect(x, y, sz, sz, border_t, border);
    }
}
