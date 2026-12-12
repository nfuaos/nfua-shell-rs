//! Crisp vector line & fill glyphs rendered via `tiny-skia`, matching
//! `nfua-osd/glyphs.py` geometry in a `24 x 24` box centred on `(0, 0)`.

use std::f32::consts::PI;
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform,
};

/// Select the speaker glyph name based on level and mute state.
pub fn speaker_name(level: i32, muted: bool) -> &'static str {
    if muted {
        "mute"
    } else if level <= 0 {
        "speaker0"
    } else if level < 33 {
        "speaker1"
    } else if level < 67 {
        "speaker2"
    } else {
        "speaker3"
    }
}

/// Draw glyph `name` centred at `(cx, cy)` inside a `size x size` device-pixel box.
pub fn draw(pixmap: &mut Pixmap, name: &str, cx: f32, cy: f32, size: f32, color: Color) -> bool {
    let scale = size / 24.0;
    let transform = Transform::from_scale(scale, scale).post_translate(cx, cy);

    let mut stroke_paint = Paint::default();
    stroke_paint.set_color(color);
    stroke_paint.anti_alias = true;

    let stroke = Stroke {
        width: 1.5,
        line_cap: LineCap::Butt,
        line_join: LineJoin::Miter,
        miter_limit: 4.0,
        ..Stroke::default()
    };

    let mut fill_paint = Paint::default();
    fill_paint.set_color(color);
    fill_paint.anti_alias = true;

    match name {
        "speaker0" => draw_speaker(pixmap, 0, &stroke_paint, &stroke, transform),
        "speaker1" => draw_speaker(pixmap, 1, &stroke_paint, &stroke, transform),
        "speaker2" => draw_speaker(pixmap, 2, &stroke_paint, &stroke, transform),
        "speaker3" => draw_speaker(pixmap, 3, &stroke_paint, &stroke, transform),
        "mute" => {
            draw_speaker_body(pixmap, &stroke_paint, &stroke, transform);
            stroke_line(pixmap, (3.5, -4.0), (11.0, 3.5), &stroke_paint, &stroke, transform);
            stroke_line(pixmap, (11.0, -4.0), (3.5, 3.5), &stroke_paint, &stroke, transform);
        }
        "sun" => draw_sun(pixmap, &stroke_paint, &stroke, transform),
        "play" => fill_poly(
            pixmap,
            &[(-5.0, -8.0), (8.0, 0.0), (-5.0, 8.0)],
            &fill_paint,
            transform,
        ),
        "pause" => {
            fill_rect(pixmap, -6.0, -8.0, 4.0, 16.0, &fill_paint, transform);
            fill_rect(pixmap, 2.0, -8.0, 4.0, 16.0, &fill_paint, transform);
        }
        "prev" => {
            fill_rect(pixmap, -8.0, -7.0, 2.5, 14.0, &fill_paint, transform);
            fill_poly(
                pixmap,
                &[(7.0, -7.0), (-4.5, 0.0), (7.0, 7.0)],
                &fill_paint,
                transform,
            );
        }
        "next" => {
            fill_rect(pixmap, 5.5, -7.0, 2.5, 14.0, &fill_paint, transform);
            fill_poly(
                pixmap,
                &[(-7.0, -7.0), (4.5, 0.0), (-7.0, 7.0)],
                &fill_paint,
                transform,
            );
        }
        "airplane" => draw_airplane(pixmap, &stroke_paint, &stroke, transform),
        "airplane_off" => {
            draw_airplane(pixmap, &stroke_paint, &stroke, transform);
            stroke_line(pixmap, (-11.0, -11.0), (11.0, 11.0), &stroke_paint, &stroke, transform);
        }
        "touchpad" => draw_touchpad(pixmap, &stroke_paint, &stroke, transform),
        "touchpad_off" => {
            draw_touchpad(pixmap, &stroke_paint, &stroke, transform);
            stroke_line(pixmap, (-11.0, -11.0), (11.0, 11.0), &stroke_paint, &stroke, transform);
        }
        _ => return false,
    }
    true
}

fn draw_speaker(
    pixmap: &mut Pixmap,
    waves: usize,
    paint: &Paint,
    stroke: &Stroke,
    transform: Transform,
) {
    draw_speaker_body(pixmap, paint, stroke, transform);
    for i in 0..waves {
        let r = 3.5 + (i as f32) * 3.5;
        let center_x = 1.0f32;
        let center_y = 0.0f32;
        let start_deg = -50.0f32;
        let end_deg = 50.0f32;
        let steps = 20;
        let mut pb = PathBuilder::new();
        for s in 0..=steps {
            let deg = start_deg + (end_deg - start_deg) * (s as f32 / steps as f32);
            let rad = deg * PI / 180.0;
            let x = center_x + r * rad.cos();
            let y = center_y - r * rad.sin();
            if s == 0 {
                pb.move_to(x, y);
            } else {
                pb.line_to(x, y);
            }
        }
        if let Some(path) = pb.finish() {
            pixmap.stroke_path(&path, paint, stroke, transform, None);
        }
    }
}

fn draw_speaker_body(pixmap: &mut Pixmap, paint: &Paint, stroke: &Stroke, transform: Transform) {
    let mut pb = PathBuilder::new();
    pb.move_to(-10.5, -3.5);
    pb.line_to(-6.0, -3.5);
    pb.line_to(-0.5, -9.0);
    pb.line_to(-0.5, 9.0);
    pb.line_to(-6.0, 3.5);
    pb.line_to(-10.5, 3.5);
    pb.close();
    if let Some(path) = pb.finish() {
        pixmap.stroke_path(&path, paint, stroke, transform, None);
    }
}

fn draw_sun(pixmap: &mut Pixmap, paint: &Paint, stroke: &Stroke, transform: Transform) {
    if let Some(circle) = PathBuilder::from_circle(0.0, 0.0, 4.75) {
        pixmap.stroke_path(&circle, paint, stroke, transform, None);
    }
    for i in 0..8 {
        let a = (i as f32) * PI / 4.0;
        stroke_line(
            pixmap,
            (7.5 * a.cos(), 7.5 * a.sin()),
            (11.0 * a.cos(), 11.0 * a.sin()),
            paint,
            stroke,
            transform,
        );
    }
}

fn draw_airplane(pixmap: &mut Pixmap, paint: &Paint, stroke: &Stroke, transform: Transform) {
    let right = [
        (1.4f32, -8.6f32),
        (1.4, -3.2),
        (10.5, 2.2),
        (10.5, 4.2),
        (1.4, 1.6),
        (1.4, 6.4),
        (4.6, 8.8),
        (4.6, 10.4),
        (0.0, 9.2),
    ];
    let mut pb = PathBuilder::new();
    pb.move_to(0.0, -10.8);
    pb.cubic_to(0.9, -10.8, 1.4, -9.8, right[0].0, right[0].1);
    for &(x, y) in &right[1..] {
        pb.line_to(x, y);
    }
    for &(x, y) in right[1..right.len() - 1].iter().rev() {
        pb.line_to(-x, y);
    }
    pb.line_to(-1.4, -8.6);
    pb.cubic_to(-1.4, -9.8, -0.9, -10.8, 0.0, -10.8);
    pb.close();
    if let Some(path) = pb.finish() {
        pixmap.stroke_path(&path, paint, stroke, transform, None);
    }
}

fn draw_touchpad(pixmap: &mut Pixmap, paint: &Paint, stroke: &Stroke, transform: Transform) {
    if let Some(path) = rounded_rect_path(-9.5, -8.0, 19.0, 16.0, 2.0) {
        pixmap.stroke_path(&path, paint, stroke, transform, None);
    }
    stroke_line(pixmap, (-9.5, 3.5), (9.5, 3.5), paint, stroke, transform);
    stroke_line(pixmap, (0.0, 3.5), (0.0, 8.0), paint, stroke, transform);
}

fn stroke_line(
    pixmap: &mut Pixmap,
    p0: (f32, f32),
    p1: (f32, f32),
    paint: &Paint,
    stroke: &Stroke,
    transform: Transform,
) {
    let mut pb = PathBuilder::new();
    pb.move_to(p0.0, p0.1);
    pb.line_to(p1.0, p1.1);
    if let Some(path) = pb.finish() {
        pixmap.stroke_path(&path, paint, stroke, transform, None);
    }
}

fn fill_poly(pixmap: &mut Pixmap, pts: &[(f32, f32)], paint: &Paint, transform: Transform) {
    if pts.is_empty() {
        return;
    }
    let mut pb = PathBuilder::new();
    pb.move_to(pts[0].0, pts[0].1);
    for &(x, y) in &pts[1..] {
        pb.line_to(x, y);
    }
    pb.close();
    if let Some(path) = pb.finish() {
        pixmap.fill_path(&path, paint, FillRule::Winding, transform, None);
    }
}

fn fill_rect(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    paint: &Paint,
    transform: Transform,
) {
    if let Some(r) = tiny_skia::Rect::from_xywh(x, y, w, h) {
        let path = PathBuilder::from_rect(r);
        pixmap.fill_path(&path, paint, FillRule::Winding, transform, None);
    }
}

/// Build a rounded-rectangle `tiny_skia::Path`.
pub fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let k = r * 0.552_284_8;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}
