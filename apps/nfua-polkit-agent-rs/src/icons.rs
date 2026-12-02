//! Self-drawn vector graphics (`tiny-skia`) composited onto `ShmSurface`:
//! - Rounded rectangles (fill + crisp stroke matching CSS border-radius)
//! - NFUA Shield banner icon (standard keyhole + destructive amber exclamation)
//! - Circular user avatar icon
//! - Password reveal/hide eye icon
//! - Crisp triangles (`▸`/`▾`) and masked password bullets (`●`)

use nfua_common_rs::shm_surface::ShmSurface;
use tiny_skia::{
    FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, Stroke, Transform,
};

/// Composite a premultiplied RGBA `tiny_skia::Pixmap` onto an X11 BGRA `ShmSurface`.
pub fn blit_pixmap(surf: &mut ShmSurface, pm: &Pixmap, x: i32, y: i32) {
    let pw = pm.width() as i32;
    let ph = pm.height() as i32;
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let src = pm.data();
    let dst = surf.pixels_mut();

    let iy_start = (-y).max(0);
    let iy_end = ph.min(sh - y);
    let ix_start = (-x).max(0);
    let ix_end = pw.min(sw - x);
    if iy_start >= iy_end || ix_start >= ix_end {
        return;
    }

    for iy in iy_start..iy_end {
        let dy = y + iy;
        let srow = (iy * pw) as usize;
        let drow = (dy * sw) as usize;
        for ix in ix_start..ix_end {
            let soff = (srow + ix as usize) * 4;
            let a = src[soff + 3] as u32;
            if a == 0 {
                continue;
            }
            let doff = (drow + (x + ix) as usize) * 4;
            if a == 255 {
                dst[doff] = src[soff + 2];
                dst[doff + 1] = src[soff + 1];
                dst[doff + 2] = src[soff];
                dst[doff + 3] = 255;
            } else {
                let inv = 255 - a;
                dst[doff] =
                    (src[soff + 2] as u32 + (dst[doff] as u32 * inv + 127) / 255).min(255) as u8;
                dst[doff + 1] = (src[soff + 1] as u32
                    + (dst[doff + 1] as u32 * inv + 127) / 255)
                    .min(255) as u8;
                dst[doff + 2] = (src[soff] as u32 + (dst[doff + 2] as u32 * inv + 127) / 255)
                    .min(255) as u8;
                dst[doff + 3] = 255;
            }
        }
    }
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let rad = r.max(0.0).min(w * 0.5).min(h * 0.5);
    let mut pb = PathBuilder::new();
    if rad <= 0.01 {
        pb.move_to(x, y);
        pb.line_to(x + w, y);
        pb.line_to(x + w, y + h);
        pb.line_to(x, y + h);
        pb.close();
        return pb.finish();
    }
    // Standard cubic Bezier approximation for 90-degree quarter-circle (`k = 0.55228475`)
    let k = rad * 0.552_284_8;
    let x1 = x + w;
    let y1 = y + h;
    pb.move_to(x + rad, y);
    pb.line_to(x1 - rad, y);
    pb.cubic_to(x1 - rad + k, y, x1, y + rad - k, x1, y + rad);
    pb.line_to(x1, y1 - rad);
    pb.cubic_to(x1, y1 - rad + k, x1 - rad + k, y1, x1 - rad, y1);
    pb.line_to(x + rad, y1);
    pb.cubic_to(x + rad - k, y1, x, y1 - rad + k, x, y1 - rad);
    pb.line_to(x, y + rad);
    pb.cubic_to(x, y + rad - k, x + rad - k, y, x + rad, y);
    pb.close();
    pb.finish()
}

/// Draw a filled and optionally bordered rounded rectangle onto `surf`.
#[allow(clippy::too_many_arguments)]
pub fn draw_rounded_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius_px: f32,
    fill: (u8, u8, u8),
    border: Option<((u8, u8, u8), f32)>,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let Some(mut pm) = Pixmap::new(w as u32, h as u32) else {
        return;
    };
    let fw = w as f32;
    let fh = h as f32;

    if let Some((bcol, bw)) = border {
        let bw = bw.max(1.0);
        // Fill full outer shape with border color, then inner inset with fill color for crisp 1px/2px edges.
        if let Some(outer) = rounded_rect_path(0.0, 0.0, fw, fh, radius_px) {
            let mut bp = Paint::default();
            bp.set_color_rgba8(bcol.0, bcol.1, bcol.2, 255);
            bp.anti_alias = true;
            pm.fill_path(&outer, &bp, FillRule::Winding, Transform::identity(), None);
        }
        let iw = (fw - bw * 2.0).max(0.0);
        let ih = (fh - bw * 2.0).max(0.0);
        let ir = (radius_px - bw).max(0.0);
        if let Some(inner) = rounded_rect_path(bw, bw, iw, ih, ir) {
            let mut fp = Paint::default();
            fp.set_color_rgba8(fill.0, fill.1, fill.2, 255);
            fp.anti_alias = true;
            pm.fill_path(&inner, &fp, FillRule::Winding, Transform::identity(), None);
        }
    } else if let Some(outer) = rounded_rect_path(0.0, 0.0, fw, fh, radius_px) {
        let mut fp = Paint::default();
        fp.set_color_rgba8(fill.0, fill.1, fill.2, 255);
        fp.anti_alias = true;
        pm.fill_path(&outer, &fp, FillRule::Winding, Transform::identity(), None);
    }

    blit_pixmap(surf, &pm, x, y);
}

fn shield_path(cx: f32, top: f32, w: f32, h: f32) -> Option<Path> {
    let half = w * 0.5;
    let mut pb = PathBuilder::new();
    pb.move_to(cx, top);
    pb.line_to(cx + half, top + h * 0.16);
    pb.line_to(cx + half, top + h * 0.48);
    pb.cubic_to(
        cx + half,
        top + h * 0.75,
        cx + half * 0.48,
        top + h * 0.92,
        cx,
        top + h,
    );
    pb.cubic_to(
        cx - half * 0.48,
        top + h * 0.92,
        cx - half,
        top + h * 0.75,
        cx - half,
        top + h * 0.48,
    );
    pb.line_to(cx - half, top + h * 0.16);
    pb.close();
    pb.finish()
}

/// 1:1 port of `ShieldBannerIcon` from `nfua_polkit_agent/ui/shield.py`.
pub fn draw_shield_banner_icon(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    size_px: i32,
    destructive: bool,
) {
    let sz = size_px.max(4) as u32;
    let Some(mut pm) = Pixmap::new(sz, sz) else {
        return;
    };
    let s = sz as f32;
    let cx = s * 0.5;
    let sw = s * 0.76;
    let sh = s * 0.86;
    let top = (s - sh) * 0.5;

    let Some(outer) = shield_path(cx, top, sw, sh) else {
        return;
    };

    if destructive {
        // Warm cream fill `#fef3c7` + white stroke
        let mut fp = Paint::default();
        fp.set_color_rgba8(0xfe, 0xf3, 0xc7, 255);
        fp.anti_alias = true;
        pm.fill_path(&outer, &fp, FillRule::Winding, Transform::identity(), None);

        let mut sp = Paint::default();
        sp.set_color_rgba8(255, 255, 255, 255);
        sp.anti_alias = true;
        let st = Stroke {
            width: (s * 0.05).max(1.5),
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        };
        pm.stroke_path(&outer, &sp, &st, Transform::identity(), None);

        // Right amber bevel facet `#fde68a`
        let mut pb = PathBuilder::new();
        pb.move_to(cx, top + sh * 0.08);
        pb.line_to(cx + sw * 0.41, top + sh * 0.21);
        pb.line_to(cx + sw * 0.41, top + sh * 0.48);
        pb.cubic_to(
            cx + sw * 0.41,
            top + sh * 0.71,
            cx + sw * 0.18,
            top + sh * 0.86,
            cx,
            top + sh * 0.92,
        );
        pb.close();
        if let Some(facet) = pb.finish() {
            let mut p = Paint::default();
            p.set_color_rgba8(0xfd, 0xe6, 0x8a, 255);
            p.anti_alias = true;
            pm.fill_path(&facet, &p, FillRule::Winding, Transform::identity(), None);
        }

        // Exclamation mark `#78350f`
        let mut ink = Paint::default();
        ink.set_color_rgba8(0x78, 0x35, 0x0f, 255);
        ink.anti_alias = true;
        let mut lp = PathBuilder::new();
        lp.move_to(cx, top + sh * 0.30);
        lp.line_to(cx, top + sh * 0.56);
        if let Some(line) = lp.finish() {
            let lst = Stroke {
                width: (s * 0.09).max(2.0),
                line_cap: LineCap::Round,
                ..Default::default()
            };
            pm.stroke_path(&line, &ink, &lst, Transform::identity(), None);
        }
        let r_dot = (s * 0.055).max(1.4);
        if let Some(dot) = PathBuilder::from_circle(cx, top + sh * 0.70, r_dot) {
            pm.fill_path(&dot, &ink, FillRule::Winding, Transform::identity(), None);
        }
    } else {
        // Translucent white fill `(255,255,255,42)` + crisp `#ffffff` stroke
        let mut fp = Paint::default();
        fp.set_color_rgba8(255, 255, 255, 42);
        fp.anti_alias = true;
        pm.fill_path(&outer, &fp, FillRule::Winding, Transform::identity(), None);

        let mut sp = Paint::default();
        sp.set_color_rgba8(255, 255, 255, 255);
        sp.anti_alias = true;
        let st = Stroke {
            width: (s * 0.055).max(1.6),
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        };
        pm.stroke_path(&outer, &sp, &st, Transform::identity(), None);

        // Right-side lighter bevel facet `(255,255,255,58)`
        let mut pb = PathBuilder::new();
        pb.move_to(cx, top + sh * 0.07);
        pb.line_to(cx + sw * 0.42, top + sh * 0.20);
        pb.line_to(cx + sw * 0.42, top + sh * 0.48);
        pb.cubic_to(
            cx + sw * 0.42,
            top + sh * 0.72,
            cx + sw * 0.18,
            top + sh * 0.87,
            cx,
            top + sh * 0.93,
        );
        pb.close();
        if let Some(facet) = pb.finish() {
            let mut p = Paint::default();
            p.set_color_rgba8(255, 255, 255, 58);
            p.anti_alias = true;
            pm.fill_path(&facet, &p, FillRule::Winding, Transform::identity(), None);
        }

        // Keyhole emblem `#ffffff`
        let mut wp = Paint::default();
        wp.set_color_rgba8(255, 255, 255, 255);
        wp.anti_alias = true;
        let kr = s * 0.095;
        let ky = top + sh * 0.40;
        if let Some(head) = PathBuilder::from_circle(cx, ky, kr) {
            pm.fill_path(&head, &wp, FillRule::Winding, Transform::identity(), None);
        }
        let mut sb = PathBuilder::new();
        sb.move_to(cx - kr * 0.55, ky + kr * 0.4);
        sb.line_to(cx + kr * 0.55, ky + kr * 0.4);
        sb.line_to(cx + kr * 0.78, ky + sh * 0.27);
        sb.line_to(cx - kr * 0.78, ky + sh * 0.27);
        sb.close();
        if let Some(stem) = sb.finish() {
            pm.fill_path(&stem, &wp, FillRule::Winding, Transform::identity(), None);
        }
    }

    blit_pixmap(surf, &pm, x, y);
}

/// 1:1 port of `UserAvatarWidget` from `nfua_polkit_agent/ui/shield.py`.
pub fn draw_user_avatar(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    size_px: i32,
    bg: (u8, u8, u8),
    fg: (u8, u8, u8),
) {
    let sz = size_px.max(4) as u32;
    let Some(mut pm) = Pixmap::new(sz, sz) else {
        return;
    };
    let s = sz as f32;
    let cx = s * 0.5;
    let cy = s * 0.5;

    let mut bp = Paint::default();
    bp.set_color_rgba8(bg.0, bg.1, bg.2, 255);
    bp.anti_alias = true;
    if let Some(circle) = PathBuilder::from_circle(cx, cy, s * 0.46) {
        pm.fill_path(&circle, &bp, FillRule::Winding, Transform::identity(), None);
    }

    let mut fp = Paint::default();
    fp.set_color_rgba8(fg.0, fg.1, fg.2, 255);
    fp.anti_alias = true;
    if let Some(head) = PathBuilder::from_circle(cx, cy - s * 0.11, s * 0.145) {
        pm.fill_path(&head, &fp, FillRule::Winding, Transform::identity(), None);
    }

    let mut pb = PathBuilder::new();
    pb.move_to(cx - s * 0.25, cy + s * 0.28);
    pb.cubic_to(
        cx - s * 0.23,
        cy + s * 0.08,
        cx + s * 0.23,
        cy + s * 0.08,
        cx + s * 0.25,
        cy + s * 0.28,
    );
    pb.close();
    if let Some(body) = pb.finish() {
        pm.fill_path(&body, &fp, FillRule::Winding, Transform::identity(), None);
    }

    blit_pixmap(surf, &pm, x, y);
}

/// 1:1 port of `eye_icon` from `nfua_polkit_agent/ui/shield.py`.
pub fn draw_eye_icon(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    size_px: i32,
    revealed: bool,
    color: (u8, u8, u8),
) {
    let sz = size_px.max(8) as u32;
    let Some(mut pm) = Pixmap::new(sz, sz) else {
        return;
    };
    let s = sz as f32;
    let sw = (s * 0.095).max(1.4);
    let cx = s * 0.5;
    let cy = s * 0.5;
    let rx = s * 0.38;
    let ry = s * 0.24;
    let pupil_r = s * 0.135;

    let mut ink = Paint::default();
    ink.set_color_rgba8(color.0, color.1, color.2, 255);
    ink.anti_alias = true;

    let st = Stroke {
        width: sw,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    };

    let mut pb = PathBuilder::new();
    pb.move_to(cx - rx, cy);
    pb.quad_to(cx, cy - ry * 1.45, cx + rx, cy);
    pb.quad_to(cx, cy + ry * 1.45, cx - rx, cy);
    if let Some(eye) = pb.finish() {
        pm.stroke_path(&eye, &ink, &st, Transform::identity(), None);
    }

    if let Some(pupil) = PathBuilder::from_circle(cx, cy, pupil_r) {
        if revealed {
            pm.fill_path(&pupil, &ink, FillRule::Winding, Transform::identity(), None);
            let d = s * 0.30;
            let mut lb = PathBuilder::new();
            lb.move_to(cx - d, cy + d);
            lb.line_to(cx + d, cy - d);
            if let Some(slash) = lb.finish() {
                let sst = Stroke {
                    width: sw * 1.15,
                    line_cap: LineCap::Round,
                    ..Default::default()
                };
                pm.stroke_path(&slash, &ink, &sst, Transform::identity(), None);
            }
        } else {
            pm.stroke_path(&pupil, &ink, &st, Transform::identity(), None);
        }
    }

    blit_pixmap(surf, &pm, x, y);
}

/// Draw a small filled right-pointing (`▸`) or down-pointing (`▾`) triangle.
pub fn draw_triangle(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    down: bool,
    color: (u8, u8, u8),
) {
    let pw = w.max(4) as u32;
    let ph = h.max(4) as u32;
    let Some(mut pm) = Pixmap::new(pw, ph) else {
        return;
    };
    let fw = pw as f32;
    let fh = ph as f32;
    let mut pb = PathBuilder::new();
    if down {
        pb.move_to(fw * 0.12, fh * 0.28);
        pb.line_to(fw * 0.88, fh * 0.28);
        pb.line_to(fw * 0.50, fh * 0.78);
    } else {
        pb.move_to(fw * 0.25, fh * 0.14);
        pb.line_to(fw * 0.82, fh * 0.50);
        pb.line_to(fw * 0.25, fh * 0.86);
    }
    pb.close();
    if let Some(path) = pb.finish() {
        let mut p = Paint::default();
        p.set_color_rgba8(color.0, color.1, color.2, 255);
        p.anti_alias = true;
        pm.fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);
    }
    blit_pixmap(surf, &pm, x, y);
}

/// Draw crisp circular password mask bullets (`●`) clipped to `[x, max_x]`.
#[allow(clippy::too_many_arguments)]
pub fn draw_password_dots(
    surf: &mut ShmSurface,
    x: i32,
    cy: i32,
    max_x: i32,
    count: usize,
    dot_radius: f32,
    step_px: f32,
    color: (u8, u8, u8),
) {
    if count == 0 || max_x <= x {
        return;
    }
    let avail_w = (max_x - x) as u32;
    let band_h = ((dot_radius * 2.0).ceil() as u32 + 4).max(8);
    let Some(mut pm) = Pixmap::new(avail_w, band_h) else {
        return;
    };
    let mid_y = (band_h as f32) * 0.5;
    let mut p = Paint::default();
    p.set_color_rgba8(color.0, color.1, color.2, 255);
    p.anti_alias = true;

    for i in 0..count {
        let cx = dot_radius + (i as f32) * step_px;
        if cx + dot_radius > avail_w as f32 {
            break;
        }
        if let Some(circle) = PathBuilder::from_circle(cx, mid_y, dot_radius) {
            pm.fill_path(&circle, &p, FillRule::Winding, Transform::identity(), None);
        }
    }
    blit_pixmap(surf, &pm, x, cy - (band_h as i32) / 2);
}
