//! Crisp vector line icons (exact 1:1 port of `nfua-actioncenter/icons.py`),
//! rounded pills, premultiplied pixmap blitting, and device-pixel X11 SHAPE rounded corners.

use std::f32::consts::{PI, TAU};

use nfua_common_rs::icon_loader::{blit_rgba_to_bgra, IconPixmap};
use nfua_common_rs::shm_surface::ShmSurface;
use x11rb::connection::Connection;
use x11rb::protocol::shape::{ConnectionExt as ShapeExt, SK, SO};
use x11rb::protocol::xproto::{ClipOrdering, Rectangle, Window};
use x11rb::rust_connection::RustConnection;

use crate::look::Rgb;

/// Cut an X11 window to a rounded rectangle in physical device pixels (matching `xwin.round_shape`).
pub fn apply_round_shape(conn: &RustConnection, win: Window, w: i32, h: i32, radius_px: i32) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = radius_px.clamp(0, (w / 2).min(h / 2));
    let mut rects = Vec::with_capacity((r as usize) * 2 + 1);
    for i in 0..r {
        let dy = (r as f32) - (i as f32 + 0.5);
        let rf = r as f32;
        let inset = (rf - (rf * rf - dy * dy).max(0.0).sqrt() + 0.5) as i32;
        let rw = (w - 2 * inset).max(0) as u16;
        rects.push(Rectangle {
            x: inset as i16,
            y: i as i16,
            width: rw,
            height: 1,
        });
        rects.push(Rectangle {
            x: inset as i16,
            y: (h - 1 - i) as i16,
            width: rw,
            height: 1,
        });
    }
    if h > 2 * r {
        rects.push(Rectangle {
            x: 0,
            y: r as i16,
            width: w as u16,
            height: (h - 2 * r) as u16,
        });
    }
    let _ = conn.shape_rectangles(SO::SET, SK::BOUNDING, ClipOrdering::UNSORTED, win, 0, 0, &rects);
    let _ = conn.flush();
}

pub fn blit_premul_pixmap(surf: &mut ShmSurface, x: i32, y: i32, pm: &tiny_skia::Pixmap) {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let pw = pm.width() as i32;
    let ph = pm.height() as i32;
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
                dst[doff] =
                    (src[soff + 2] as u32 + (dst[doff] as u32 * inv + 127) / 255).min(255) as u8;
                dst[doff + 1] = (src[soff + 1] as u32 + (dst[doff + 1] as u32 * inv + 127) / 255)
                    .min(255) as u8;
                dst[doff + 2] =
                    (src[soff] as u32 + (dst[doff + 2] as u32 * inv + 127) / 255).min(255) as u8;
                dst[doff + 3] = 255;
            }
        }
    }
}

pub fn blit_icon_pixmap(surf: &mut ShmSurface, x: i32, y: i32, icon: &IconPixmap) {
    let sw = surf.width();
    let sh = surf.height();
    blit_rgba_to_bgra(surf.pixels_mut(), sw, sh, x, y, icon);
}

pub fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<tiny_skia::Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius.min(w * 0.5).min(h * 0.5).max(0.0);
    let k = 0.552_284_8 * r;
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    if r > 0.0 {
        pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    }
    pb.line_to(x + w, y + h - r);
    if r > 0.0 {
        pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    }
    pb.line_to(x + r, y + h);
    if r > 0.0 {
        pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    }
    pb.line_to(x, y + r);
    if r > 0.0 {
        pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    }
    pb.close();
    pb.finish()
}

#[allow(clippy::too_many_arguments)]
pub fn draw_rounded_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: f32,
    fill: Option<Rgb>,
    border: Option<(Rgb, f32)>,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let Some(mut pm) = tiny_skia::Pixmap::new(w as u32, h as u32) else {
        if let Some(c) = fill {
            surf.fill_rect(x, y, w, h, c);
        }
        return;
    };
    let tf = tiny_skia::Transform::identity();
    if let Some(fc) = fill {
        if let Some(path) = rounded_rect_path(0.0, 0.0, w as f32, h as f32, radius) {
            let mut p = tiny_skia::Paint::default();
            p.set_color_rgba8(fc.0, fc.1, fc.2, 255);
            p.anti_alias = true;
            pm.fill_path(&path, &p, tiny_skia::FillRule::Winding, tf, None);
        }
    }
    if let Some((bc, bw)) = border {
        let inset = bw * 0.5;
        if let Some(path) = rounded_rect_path(
            inset,
            inset,
            (w as f32 - bw).max(1.0),
            (h as f32 - bw).max(1.0),
            (radius - inset).max(0.0),
        ) {
            let mut sp = tiny_skia::Paint::default();
            sp.set_color_rgba8(bc.0, bc.1, bc.2, 255);
            sp.anti_alias = true;
            let st = tiny_skia::Stroke {
                width: bw,
                ..Default::default()
            };
            pm.stroke_path(&path, &sp, &st, tf, None);
        }
    }
    blit_premul_pixmap(surf, x, y, &pm);
}

pub fn draw_circle(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    r: f32,
    fill: Option<Rgb>,
    stroke: Option<(Rgb, f32)>,
) {
    let pad = stroke.map(|(_, w)| w).unwrap_or(0.0) + 2.0;
    let dim = ((r + pad) * 2.0).ceil() as u32;
    if dim < 2 {
        return;
    }
    let Some(mut pm) = tiny_skia::Pixmap::new(dim, dim) else {
        return;
    };
    let oc = dim as f32 * 0.5;
    let Some(path) = tiny_skia::PathBuilder::from_circle(oc, oc, r) else {
        return;
    };
    let tf = tiny_skia::Transform::identity();
    if let Some(fc) = fill {
        let mut p = tiny_skia::Paint::default();
        p.set_color_rgba8(fc.0, fc.1, fc.2, 255);
        p.anti_alias = true;
        pm.fill_path(&path, &p, tiny_skia::FillRule::Winding, tf, None);
    }
    if let Some((sc, sw)) = stroke {
        let mut p = tiny_skia::Paint::default();
        p.set_color_rgba8(sc.0, sc.1, sc.2, 255);
        p.anti_alias = true;
        let st = tiny_skia::Stroke {
            width: sw,
            ..Default::default()
        };
        pm.stroke_path(&path, &p, &st, tf, None);
    }
    blit_premul_pixmap(
        surf,
        (cx - oc).round() as i32,
        (cy - oc).round() as i32,
        &pm,
    );
}

/// Draw an `icons.py` vector icon centred at `(cx_phys, cy_phys)` with logical box `size_logical`
/// at `scale`. Uses the exact 24×24 coordinate space centred on `(0, 0)` from `icons.py`!
pub fn draw_icon(
    surf: &mut ShmSurface,
    name: &str,
    cx_phys: f32,
    cy_phys: f32,
    size_logical: f32,
    color: Rgb,
    scale: f32,
) {
    let box_px = ((size_logical * scale).ceil() as i32 + 6).max(8);
    let Some(mut pm) = tiny_skia::Pixmap::new(box_px as u32, box_px as u32) else {
        return;
    };
    let half = box_px as f32 * 0.5;
    let k = (size_logical * scale) / 24.0;
    let tf = tiny_skia::Transform::from_scale(k, k).post_translate(half, half);

    let mut paint = tiny_skia::Paint::default();
    paint.set_color_rgba8(color.0, color.1, color.2, 255);
    paint.anti_alias = true;

    let stroke_w = if size_logical >= 14.0 { 1.7 } else { 2.0 };
    let stroke = tiny_skia::Stroke {
        width: stroke_w,
        line_cap: tiny_skia::LineCap::Round,
        line_join: tiny_skia::LineJoin::Round,
        ..Default::default()
    };

    let stroke_pb = |pm: &mut tiny_skia::Pixmap, pb: tiny_skia::PathBuilder, st: &tiny_skia::Stroke| {
        if let Some(path) = pb.finish() {
            pm.stroke_path(&path, &paint, st, tf, None);
        }
    };
    let fill_pb = |pm: &mut tiny_skia::Pixmap, pb: tiny_skia::PathBuilder| {
        if let Some(path) = pb.finish() {
            pm.fill_path(&path, &paint, tiny_skia::FillRule::Winding, tf, None);
        }
    };
    let add_arc = |pb: &mut tiny_skia::PathBuilder, cx: f32, cy: f32, rx: f32, ry: f32, start_deg: f32, span_deg: f32| {
        // Qt angles: 0 deg = 3 o'clock, positive = counter-clockwise (so y = -sin)
        let steps = ((span_deg.abs() / 8.0).ceil() as usize).max(6);
        for i in 0..=steps {
            let deg = start_deg + span_deg * (i as f32 / steps as f32);
            let rad = deg.to_radians();
            let px = cx + rx * rad.cos();
            let py = cy - ry * rad.sin();
            if i == 0 {
                pb.move_to(px, py);
            } else {
                pb.line_to(px, py);
            }
        }
    };
    let add_rrect = |pm: &mut tiny_skia::Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32| {
        if let Some(path) = rounded_rect_path(x, y, w, h, r) {
            pm.stroke_path(&path, &paint, &stroke, tf, None);
        }
    };

    match name {
        "night" => {
            // Crescent moon (outline approximation of circle minus offset circle)
            let mut pb = tiny_skia::PathBuilder::new();
            add_arc(&mut pb, 0.0, 0.0, 9.0, 9.0, 102.0, 238.0);
            add_arc(&mut pb, 5.5, -4.5, 8.0, 8.0, 250.0, -118.0);
            pb.close();
            stroke_pb(&mut pm, pb, &stroke);
        }
        "network" | "network_off" => {
            // Monitor + bottom-left wired plug matching Python Tray-Net wired icon
            add_rrect(&mut pm, -6.5, -9.0, 16.5, 11.5, 1.0);
            let mut pb = tiny_skia::PathBuilder::new();
            // Monitor stand
            pb.move_to(1.75, 2.5);
            pb.line_to(1.75, 6.0);
            pb.move_to(-1.5, 6.0);
            pb.line_to(5.0, 6.0);
            // Plug at lower-left
            pb.move_to(-10.0, 1.0);
            pb.line_to(-10.0, 4.5);
            pb.move_to(-7.5, 1.0);
            pb.line_to(-7.5, 4.5);
            pb.move_to(-10.5, 4.5);
            pb.line_to(-7.0, 4.5);
            pb.line_to(-7.0, 8.0);
            pb.line_to(-10.5, 8.0);
            pb.close();
            pb.move_to(-8.75, 8.0);
            pb.line_to(-8.75, 10.5);
            if name == "network_off" {
                pb.move_to(-10.0, -10.0);
                pb.line_to(10.0, 10.0);
            }
            stroke_pb(&mut pm, pb, &stroke);
        }
        "dnd" => {
            if let Some(c) = tiny_skia::PathBuilder::from_circle(0.0, 0.0, 9.5) {
                pm.stroke_path(&c, &paint, &stroke, tf, None);
            }
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(-5.0, 0.0);
            pb.line_to(5.0, 0.0);
            stroke_pb(&mut pm, pb, &stroke);
        }
        "snip" => {
            let mut dash_st = stroke.clone();
            dash_st.dash = tiny_skia::StrokeDash::new(vec![3.2, 2.6], 0.0);
            if let Some(rect) = tiny_skia::Rect::from_xywh(-10.0, -8.0, 16.0, 13.0) {
                let p = tiny_skia::PathBuilder::from_rect(rect);
                pm.stroke_path(&p, &paint, &dash_st, tf, None);
            }
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(2.0, 1.0);
            pb.line_to(10.0, 7.0);
            pb.line_to(6.5, 7.5);
            pb.line_to(8.5, 11.0);
            pb.line_to(6.5, 12.0);
            pb.line_to(4.5, 8.5);
            pb.line_to(2.0, 11.0);
            pb.close();
            fill_pb(&mut pm, pb);
        }
        "mic" | "mic_off" => {
            add_rrect(&mut pm, -3.5, -11.0, 7.0, 13.0, 3.5);
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(-7.5, -2.0);
            pb.cubic_to(-7.5, 8.0, 7.5, 8.0, 7.5, -2.0);
            pb.move_to(0.0, 5.5);
            pb.line_to(0.0, 10.5);
            pb.move_to(-4.0, 10.5);
            pb.line_to(4.0, 10.5);
            if name == "mic_off" {
                pb.move_to(-10.0, -10.0);
                pb.line_to(10.0, 10.0);
            }
            stroke_pb(&mut pm, pb, &stroke);
        }
        "sun" => {
            if let Some(c) = tiny_skia::PathBuilder::from_circle(0.0, 0.0, 4.5) {
                pm.stroke_path(&c, &paint, &stroke, tf, None);
            }
            let mut pb = tiny_skia::PathBuilder::new();
            for i in 0..8 {
                let a = (i as f32) * PI / 4.0;
                pb.move_to(7.5 * a.cos(), 7.5 * a.sin());
                pb.line_to(10.5 * a.cos(), 10.5 * a.sin());
            }
            stroke_pb(&mut pm, pb, &stroke);
        }
        "layers" => {
            let mut pb = tiny_skia::PathBuilder::new();
            // Back window
            pb.move_to(-10.0, -9.0);
            pb.line_to(3.0, -9.0);
            pb.line_to(3.0, 1.0);
            pb.line_to(-10.0, 1.0);
            pb.close();
            pb.move_to(-10.0, -6.0);
            pb.line_to(3.0, -6.0);
            // Front window
            pb.move_to(-3.0, -2.0);
            pb.line_to(10.0, -2.0);
            pb.line_to(10.0, 8.0);
            pb.line_to(-3.0, 8.0);
            pb.close();
            pb.move_to(-3.0, 1.0);
            pb.line_to(10.0, 1.0);
            stroke_pb(&mut pm, pb, &stroke);
        }
        "screen_off" => {
            add_rrect(&mut pm, -11.0, -9.0, 22.0, 15.0, 1.5);
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(-4.0, 10.0);
            pb.line_to(4.0, 10.0);
            pb.move_to(0.0, 6.0);
            pb.line_to(0.0, 10.0);
            add_arc(&mut pb, 0.0, -2.0, 4.5, 4.5, 125.0, 290.0);
            pb.move_to(0.0, -7.5);
            pb.line_to(0.0, -2.0);
            stroke_pb(&mut pm, pb, &stroke);
        }
        "fan" => {
            if let Some(c) = tiny_skia::PathBuilder::from_circle(0.0, 0.0, 2.2) {
                pm.stroke_path(&c, &paint, &stroke, tf, None);
            }
            if let Some(c) = tiny_skia::PathBuilder::from_circle(0.0, 0.0, 11.0) {
                pm.stroke_path(&c, &paint, &stroke, tf, None);
            }
            for i in 0..3 {
                let rot = tiny_skia::Transform::from_rotate((i * 120) as f32).post_concat(tf);
                let mut pb = tiny_skia::PathBuilder::new();
                pb.move_to(0.0, -2.5);
                pb.cubic_to(-6.0, -6.0, -4.0, -12.0, 1.5, -11.0);
                pb.cubic_to(5.0, -10.0, 4.0, -5.0, 0.5, -2.5);
                if let Some(path) = pb.finish() {
                    pm.stroke_path(&path, &paint, &stroke, rot, None);
                }
            }
        }
        "settings" => {
            let mut pb = tiny_skia::PathBuilder::new();
            let n = 8;
            let mut first = true;
            for i in 0..(n * 2) {
                let a0 = (i as f32 / (n * 2) as f32) * TAU;
                let r = if i % 2 == 0 { 10.5 } else { 8.0 };
                for da in [-0.17f32, 0.17f32] {
                    let px = r * (a0 + da).cos();
                    let py = r * (a0 + da).sin();
                    if first {
                        pb.move_to(px, py);
                        first = false;
                    } else {
                        pb.line_to(px, py);
                    }
                }
            }
            pb.close();
            stroke_pb(&mut pm, pb, &stroke);
            if let Some(c) = tiny_skia::PathBuilder::from_circle(0.0, 0.0, 3.5) {
                pm.stroke_path(&c, &paint, &stroke, tf, None);
            }
        }
        "speaker" | "speaker_off" => {
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(-11.0, -4.0);
            pb.line_to(-6.0, -4.0);
            pb.line_to(0.0, -10.0);
            pb.line_to(0.0, 10.0);
            pb.line_to(-6.0, 4.0);
            pb.line_to(-11.0, 4.0);
            pb.close();
            if name == "speaker" {
                for r in [5.0f32, 9.0f32] {
                    add_arc(&mut pb, 1.0, 0.0, r, r, -50.0, 100.0);
                }
            } else {
                pb.move_to(4.0, -4.0);
                pb.line_to(11.0, 3.0);
                pb.move_to(11.0, -4.0);
                pb.line_to(4.0, 3.0);
            }
            stroke_pb(&mut pm, pb, &stroke);
        }
        "close" => {
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(-7.0, -7.0);
            pb.line_to(7.0, 7.0);
            pb.move_to(7.0, -7.0);
            pb.line_to(-7.0, 7.0);
            stroke_pb(&mut pm, pb, &stroke);
        }
        "chevron_up" => {
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(-8.0, 4.0);
            pb.line_to(0.0, -4.0);
            pb.line_to(8.0, 4.0);
            stroke_pb(&mut pm, pb, &stroke);
        }
        "chevron_down" => {
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(-8.0, -4.0);
            pb.line_to(0.0, 4.0);
            pb.line_to(8.0, -4.0);
            stroke_pb(&mut pm, pb, &stroke);
        }
        "bell" | "bell_dot" => {
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(-9.0, -10.0);
            pb.line_to(9.0, -10.0);
            pb.quad_to(11.0, -10.0, 11.0, -8.0);
            pb.line_to(11.0, 4.0);
            pb.quad_to(11.0, 6.0, 9.0, 6.0);
            pb.line_to(-1.0, 6.0);
            pb.line_to(-7.0, 11.0);
            pb.line_to(-7.0, 6.0);
            pb.line_to(-9.0, 6.0);
            pb.quad_to(-11.0, 6.0, -11.0, 4.0);
            pb.line_to(-11.0, -8.0);
            pb.quad_to(-11.0, -10.0, -9.0, -10.0);
            if name == "bell_dot" {
                pb.move_to(-6.0, -5.0);
                pb.line_to(6.0, -5.0);
                pb.move_to(-6.0, -1.0);
                pb.line_to(6.0, -1.0);
                pb.move_to(-6.0, 3.0);
                pb.line_to(2.0, 3.0);
            }
            stroke_pb(&mut pm, pb, &stroke);
        }
        "clipboard" => {
            if let Some(rect) = tiny_skia::Rect::from_xywh(-8.0, -8.0, 16.0, 19.0) {
                let p = tiny_skia::PathBuilder::from_rect(rect);
                pm.stroke_path(&p, &paint, &stroke, tf, None);
            }
            if let Some(rect) = tiny_skia::Rect::from_xywh(-4.0, -11.0, 8.0, 5.0) {
                let p = tiny_skia::PathBuilder::from_rect(rect);
                pm.fill_path(&p, &paint, tiny_skia::FillRule::Winding, tf, None);
            }
            let mut pb = tiny_skia::PathBuilder::new();
            for y in [-1.0f32, 3.0, 7.0] {
                pb.move_to(-4.5, y);
                pb.line_to(4.5, y);
            }
            stroke_pb(&mut pm, pb, &stroke);
        }
        "play" => {
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(-6.0, -9.0);
            pb.line_to(9.0, 0.0);
            pb.line_to(-6.0, 9.0);
            pb.close();
            fill_pb(&mut pm, pb);
        }
        "pause" => {
            for x in [-7.0f32, 2.0] {
                if let Some(rect) = tiny_skia::Rect::from_xywh(x, -9.0, 5.0, 18.0) {
                    let p = tiny_skia::PathBuilder::from_rect(rect);
                    pm.fill_path(&p, &paint, tiny_skia::FillRule::Winding, tf, None);
                }
            }
        }
        "next" => {
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(-8.0, -8.0);
            pb.line_to(4.0, 0.0);
            pb.line_to(-8.0, 8.0);
            pb.close();
            fill_pb(&mut pm, pb);
            let mut ln = tiny_skia::PathBuilder::new();
            ln.move_to(7.5, -8.0);
            ln.line_to(7.5, 8.0);
            stroke_pb(&mut pm, ln, &stroke);
        }
        "prev" => {
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(8.0, -8.0);
            pb.line_to(-4.0, 0.0);
            pb.line_to(8.0, 8.0);
            pb.close();
            fill_pb(&mut pm, pb);
            let mut ln = tiny_skia::PathBuilder::new();
            ln.move_to(-7.5, -8.0);
            ln.line_to(-7.5, 8.0);
            stroke_pb(&mut pm, ln, &stroke);
        }
        "note" => {
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(-3.0, 7.0);
            pb.line_to(-3.0, -9.0);
            pb.line_to(8.0, -11.0);
            pb.line_to(8.0, 5.0);
            stroke_pb(&mut pm, pb, &stroke);
            for (ex, ey) in [(-6.0f32, 7.0f32), (5.0, 5.0)] {
                if let Some(c) = tiny_skia::PathBuilder::from_circle(ex, ey, 3.1) {
                    pm.fill_path(&c, &paint, tiny_skia::FillRule::Winding, tf, None);
                }
            }
        }
        "clock" => {
            if let Some(c) = tiny_skia::PathBuilder::from_circle(0.0, 0.0, 9.5) {
                pm.stroke_path(&c, &paint, &stroke, tf, None);
            }
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(0.0, -5.5);
            pb.line_to(0.0, 0.0);
            pb.line_to(4.0, 2.5);
            stroke_pb(&mut pm, pb, &stroke);
        }
        "search" => {
            if let Some(c) = tiny_skia::PathBuilder::from_circle(-2.0, -2.0, 6.5) {
                pm.stroke_path(&c, &paint, &stroke, tf, None);
            }
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(3.0, 3.0);
            pb.line_to(9.5, 9.5);
            stroke_pb(&mut pm, pb, &stroke);
        }
        "pulse" => {
            if let Some(rect) = tiny_skia::Rect::from_xywh(-10.0, -8.0, 20.0, 16.0) {
                let p = tiny_skia::PathBuilder::from_rect(rect);
                pm.stroke_path(&p, &paint, &stroke, tf, None);
            }
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(-10.0, 3.0);
            pb.line_to(-5.0, 3.0);
            pb.line_to(-2.0, -4.0);
            pb.line_to(2.0, 5.0);
            pb.line_to(5.0, -1.0);
            pb.line_to(10.0, -1.0);
            stroke_pb(&mut pm, pb, &stroke);
        }
        "bluetooth" | "bluetooth_off" | "device" => {
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(-5.5, -5.0);
            pb.line_to(5.0, 5.0);
            pb.line_to(0.0, 10.0);
            pb.line_to(0.0, -10.0);
            pb.line_to(5.0, -5.0);
            pb.line_to(-5.5, 5.0);
            if name == "bluetooth_off" {
                pb.move_to(-9.0, -9.0);
                pb.line_to(9.0, 9.0);
            }
            stroke_pb(&mut pm, pb, &stroke);
        }
        "connect" => {
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(-10.0, -1.0);
            pb.line_to(-10.0, -8.0);
            pb.line_to(10.0, -8.0);
            pb.line_to(10.0, 7.0);
            pb.line_to(2.0, 7.0);
            add_arc(&mut pb, -10.0, 7.0, 6.0, 6.0, 0.0, 90.0);
            add_arc(&mut pb, -10.0, 7.0, 10.0, 10.0, 0.0, 90.0);
            stroke_pb(&mut pm, pb, &stroke);
            if let Some(c) = tiny_skia::PathBuilder::from_circle(-10.0, 7.0, 1.3) {
                pm.fill_path(&c, &paint, tiny_skia::FillRule::Winding, tf, None);
            }
        }
        "wifi" | "wifi_off" => {
            let mut pb = tiny_skia::PathBuilder::new();
            for r in [4.5f32, 9.0, 13.5] {
                add_arc(&mut pb, 0.0, 7.0, r, r, 50.0, 80.0);
            }
            if name == "wifi_off" {
                pb.move_to(-9.0, -9.0);
                pb.line_to(9.0, 9.0);
            }
            stroke_pb(&mut pm, pb, &stroke);
            if let Some(c) = tiny_skia::PathBuilder::from_circle(0.0, 7.0, 1.3) {
                pm.fill_path(&c, &paint, tiny_skia::FillRule::Winding, tf, None);
            }
        }
        "airplane" => {
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(0.0, -10.0);
            pb.cubic_to(1.5, -10.0, 1.5, -7.0, 1.5, -4.0);
            pb.line_to(10.0, 1.5);
            pb.line_to(10.0, 4.0);
            pb.line_to(1.5, 1.0);
            pb.line_to(1.5, 6.5);
            pb.line_to(4.0, 8.5);
            pb.line_to(4.0, 10.5);
            pb.line_to(0.0, 9.0);
            pb.line_to(-4.0, 10.5);
            pb.line_to(-4.0, 8.5);
            pb.line_to(-1.5, 6.5);
            pb.line_to(-1.5, 1.0);
            pb.line_to(-10.0, 4.0);
            pb.line_to(-10.0, 1.5);
            pb.line_to(-1.5, -4.0);
            pb.cubic_to(-1.5, -7.0, -1.5, -10.0, 0.0, -10.0);
            stroke_pb(&mut pm, pb, &stroke);
        }
        "battery_saver" => {
            add_rrect(&mut pm, -11.0, -5.5, 19.0, 11.0, 1.5);
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(10.5, -2.0);
            pb.line_to(10.5, 2.0);
            pb.move_to(-7.0, 0.0);
            pb.line_to(-3.0, 0.0);
            pb.line_to(-1.0, -3.0);
            pb.line_to(1.0, 3.0);
            pb.line_to(3.0, 0.0);
            pb.line_to(5.0, 0.0);
            stroke_pb(&mut pm, pb, &stroke);
        }
        "pencil" => {
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(-8.0, 8.0);
            pb.line_to(-7.0, 3.0);
            pb.line_to(5.0, -9.0);
            pb.line_to(9.0, -5.0);
            pb.line_to(-3.0, 7.0);
            pb.close();
            pb.move_to(2.0, -6.0);
            pb.line_to(6.0, -2.0);
            stroke_pb(&mut pm, pb, &stroke);
        }
        "coffee" => {
            add_rrect(&mut pm, -8.0, -2.0, 13.0, 11.0, 2.5);
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(5.0, 0.0);
            pb.cubic_to(10.0, 0.0, 10.0, 6.5, 5.0, 6.5);
            pb.move_to(-9.0, 10.0);
            pb.line_to(6.0, 10.0);
            pb.move_to(-4.0, -9.0);
            pb.line_to(-4.0, -5.5);
            pb.move_to(1.0, -10.0);
            pb.line_to(1.0, -5.5);
            stroke_pb(&mut pm, pb, &stroke);
        }
        _ => {
            if let Some(c) = tiny_skia::PathBuilder::from_circle(0.0, 0.0, 6.0) {
                pm.stroke_path(&c, &paint, &stroke, tf, None);
            }
        }
    }

    blit_premul_pixmap(
        surf,
        (cx_phys - half).round() as i32,
        (cy_phys - half).round() as i32,
        &pm,
    );
}
