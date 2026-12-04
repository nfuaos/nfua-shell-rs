//! 1:1 Split Arc Blades radial wheel renderer + strict 90° sharp 3×3 Start button renderer.
//!
//! Shared by both the resident XShape radial popup wheel and the Configurator's live preview
//! (`WheelPreview`) and Start button pattern designer (`StartTab`).

use std::f32::consts::PI;

use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use tiny_skia::{
    Color, FillRule, GradientStop, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Point,
    RadialGradient, SpreadMode, Stroke, StrokeDash, Transform,
};

use crate::model::{
    parse_rgb, shade_for_bar, short_summary, start_button_size, worst_bar_contrast, LogoPattern,
    Preset,
};

pub const R_IN: f32 = 42.0;
pub const R_BLADE_IN: f32 = 49.0;
pub const R_BLADE_OUT: f32 = 136.0;
pub const R_RIM: f32 = 143.0;
pub const R_OUT: f32 = 150.0;
pub const POP_OUT: f32 = 7.0;
pub const MARGIN: f32 = 18.0;
pub const OUTER_BOUND: f32 = R_OUT + MARGIN; // 168.0
pub const SIDE_LOGICAL: f32 = 2.0 * OUTER_BOUND; // 336.0
pub const GAP_DEG: f32 = 3.5;

const PT_TO_PX: f32 = 96.0 / 72.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoverTarget {
    None,
    Centre,
    Slice(usize),
}

pub fn slice_angles(n: usize, i: usize) -> (f32, f32) {
    let nf = n.max(1) as f32;
    let span = 360.0 / nf;
    let rot = if n == 3 { 60.0 } else { 0.0 };
    let start = 90.0 + rot - span * 0.5 - (i as f32) * span;
    (start, span)
}

pub fn index_for_angle(n: usize, ang_deg: f32) -> usize {
    let nf = n.max(1) as f32;
    let span = 360.0 / nf;
    let rot = if n == 3 { 60.0 } else { 0.0 };
    let rel = (90.0 + rot + span * 0.5 - ang_deg).rem_euclid(360.0);
    ((rel / span).floor() as usize) % n.max(1)
}

pub fn luma(rgb: (u8, u8, u8)) -> f32 {
    0.2126 * (rgb.0 as f32 / 255.0)
        + 0.7152 * (rgb.1 as f32 / 255.0)
        + 0.0722 * (rgb.2 as f32 / 255.0)
}

pub fn mix_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let m = |x: u8, y: u8| -> u8 {
        ((x as f32) + ((y as f32) - (x as f32)) * t).clamp(0.0, 255.0) as u8
    };
    (m(a.0, b.0), m(a.1, b.1), m(a.2, b.2))
}

pub fn push_arc(
    pb: &mut PathBuilder,
    cx: f32,
    cy: f32,
    r: f32,
    start_deg: f32,
    span_deg: f32,
    move_first: bool,
) {
    let steps = ((span_deg.abs() / 4.0).ceil() as usize).max(8);
    for s in 0..=steps {
        let deg = start_deg + span_deg * (s as f32 / steps as f32);
        let rad = deg * PI / 180.0;
        let x = cx + r * rad.cos();
        let y = cy - r * rad.sin();
        if s == 0 && move_first {
            pb.move_to(x, y);
        } else {
            pb.line_to(x, y);
        }
    }
}

/// Draw crisp vector icons matching FluentSystemIcons-Regular (`top_speed`, `gauge`, `arrow_undo`,
/// `flash`, `sparkle`).
pub fn draw_preset_icon(
    pm: &mut Pixmap,
    icon: &str,
    cx: f32,
    cy: f32,
    sz: f32,
    fg: (u8, u8, u8),
) {
    let mut paint = Paint::default();
    paint.set_color_rgba8(fg.0, fg.1, fg.2, 255);
    paint.anti_alias = true;
    let r = sz * 0.42;
    let sw = (sz * 0.095).max(1.5);
    let stroke = Stroke {
        width: sw,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };

    match icon {
        "presets.maxfps" => {
            // Fluent `top_speed`: open speedometer dial (~220 deg) + inner tick marks + needle
            let dc_y = cy + r * 0.14;
            let rad = r * 0.92;
            let mut pb = PathBuilder::new();
            push_arc(&mut pb, cx, dc_y, rad, 210.0, -240.0, true);
            if let Some(p) = pb.finish() {
                pm.stroke_path(&p, &paint, &stroke, Transform::identity(), None);
            }
            // Radial tick marks around inside of dial
            let tick_st = Stroke {
                width: (sw * 0.8).max(1.2),
                line_cap: LineCap::Round,
                ..Stroke::default()
            };
            for deg in [195.0f32, 160.0, 125.0, 90.0, 55.0, 20.0, -15.0] {
                let a = deg * PI / 180.0;
                let r1 = rad * 0.78;
                let r2 = rad * 0.60;
                let mut tb = PathBuilder::new();
                tb.move_to(cx + r1 * a.cos(), dc_y - r1 * a.sin());
                tb.line_to(cx + r2 * a.cos(), dc_y - r2 * a.sin());
                if let Some(p) = tb.finish() {
                    pm.stroke_path(&p, &paint, &tick_st, Transform::identity(), None);
                }
            }
            // Needle pointing up-right (~50 deg)
            let na = 50.0f32 * PI / 180.0;
            let mut nb = PathBuilder::new();
            nb.move_to(cx, dc_y);
            nb.line_to(cx + rad * 0.62 * na.cos(), dc_y - rad * 0.62 * na.sin());
            if let Some(p) = nb.finish() {
                pm.stroke_path(&p, &paint, &stroke, Transform::identity(), None);
            }
            if let Some(dot) = PathBuilder::from_circle(cx, dc_y, sw * 0.9) {
                pm.fill_path(&dot, &paint, FillRule::Winding, Transform::identity(), None);
            }
        }
        "presets.smooth" => {
            // Fluent `gauge`: circular outer ring + inner gauge arc + teardrop needle
            let rad = r * 0.92;
            if let Some(outer) = PathBuilder::from_circle(cx, cy, rad) {
                pm.stroke_path(&outer, &paint, &stroke, Transform::identity(), None);
            }
            let inner_r = rad * 0.68;
            let mut pb = PathBuilder::new();
            push_arc(&mut pb, cx, cy, inner_r, 205.0, -230.0, true);
            if let Some(p) = pb.finish() {
                let st2 = Stroke {
                    width: (sw * 0.78).max(1.2),
                    line_cap: LineCap::Round,
                    ..Stroke::default()
                };
                pm.stroke_path(&p, &paint, &st2, Transform::identity(), None);
            }
            // Teardrop needle pointing up-right (~55 deg)
            let na = 55.0f32 * PI / 180.0;
            let mut nb = PathBuilder::new();
            nb.move_to(cx - rad * 0.10 * na.cos(), cy + rad * 0.10 * na.sin());
            nb.line_to(cx + rad * 0.56 * na.cos(), cy - rad * 0.56 * na.sin());
            if let Some(p) = nb.finish() {
                pm.stroke_path(&p, &paint, &stroke, Transform::identity(), None);
            }
            if let Some(dot) = PathBuilder::from_circle(cx, cy + rad * 0.08, sw * 0.95) {
                pm.fill_path(&dot, &paint, FillRule::Winding, Transform::identity(), None);
            }
        }
        "presets.normal" => {
            // Fluent `arrow_undo`: horizontal top bar with '<' arrowhead on left,
            // smooth right-hand arc curving down-left (1:1 with FluentSystemIcons arrow_undo)
            let top_y = cy - r * 0.42;
            let left_x = cx - r * 0.62;
            let arc_cx = cx + r * 0.08;
            let arc_cy = cy + r * 0.08;
            let arc_r = r * 0.50;
            let mut pb = PathBuilder::new();
            pb.move_to(left_x, top_y);
            pb.line_to(arc_cx, top_y);
            push_arc(&mut pb, arc_cx, arc_cy, arc_r, 90.0, -135.0, false);
            pb.line_to(cx - r * 0.34, cy + r * 0.84);
            if let Some(p) = pb.finish() {
                pm.stroke_path(&p, &paint, &stroke, Transform::identity(), None);
            }
            // Arrowhead at (left_x, top_y)
            let ah = r * 0.34;
            let mut ab = PathBuilder::new();
            ab.move_to(left_x + ah, top_y - ah);
            ab.line_to(left_x, top_y);
            ab.line_to(left_x + ah, top_y + ah);
            if let Some(p) = ab.finish() {
                pm.stroke_path(&p, &paint, &stroke, Transform::identity(), None);
            }
        }
        "presets.beauty" => {
            // 4-point sparkle + small secondary star
            let mut draw_star = |sx: f32, sy: f32, sr: f32| {
                let mut pb = PathBuilder::new();
                let inner = sr * 0.28;
                for k in 0..8 {
                    let rad = (k as f32) * PI / 4.0;
                    let rr = if k % 2 == 0 { sr } else { inner };
                    let x = sx + rr * rad.cos();
                    let y = sy + rr * rad.sin();
                    if k == 0 {
                        pb.move_to(x, y);
                    } else {
                        pb.line_to(x, y);
                    }
                }
                pb.close();
                if let Some(p) = pb.finish() {
                    pm.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
                }
            };
            draw_star(cx - r * 0.18, cy - r * 0.10, r * 0.72);
            draw_star(cx + r * 0.52, cy + r * 0.42, r * 0.36);
        }
        _ => {
            // Fluent `flash`: lightning bolt
            let mut pb = PathBuilder::new();
            pb.move_to(cx + r * 0.15, cy - r);
            pb.line_to(cx - r * 0.55, cy + r * 0.08);
            pb.line_to(cx - r * 0.02, cy + r * 0.08);
            pb.line_to(cx - r * 0.18, cy + r);
            pb.line_to(cx + r * 0.55, cy - r * 0.08);
            pb.line_to(cx + r * 0.02, cy - r * 0.08);
            pb.close();
            if let Some(p) = pb.finish() {
                pm.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
            }
        }
    }
}

fn inside_blade(n: usize, i: usize, x: f32, y: f32) -> bool {
    let r = (x * x + y * y).sqrt();
    if r < R_BLADE_IN + 3.0 || r > R_BLADE_OUT - 3.0 {
        return false;
    }
    let (start, span) = slice_angles(n, i);
    let b_start = start + GAP_DEG * 0.5;
    let b_span = span - GAP_DEG;
    let ang = (-y).atan2(x).to_degrees();
    let rel = (ang - b_start).rem_euclid(360.0);
    if !(0.0..=b_span).contains(&rel) {
        return false;
    }
    if n > 1 {
        for edge in [b_start, b_start + b_span] {
            let e = edge * PI / 180.0;
            if (-x * e.sin() - y * e.cos()).abs() < 3.5 && (x * e.cos() - y * e.sin()) > 0.0 {
                return false;
            }
        }
    }
    true
}

fn room_in_blade(n: usize, i: usize, ax: f32, y0: f32, y1: f32) -> Option<(f32, f32)> {
    let mut lo = -R_BLADE_OUT;
    let mut hi = R_BLADE_OUT;
    for y in [y0, (y0 + y1) * 0.5, y1] {
        if !inside_blade(n, i, ax, y) {
            return None;
        }
        let mut l = ax;
        while l - 2.0 > -R_BLADE_OUT && inside_blade(n, i, l - 2.0, y) {
            l -= 2.0;
        }
        let mut r = ax;
        while r + 2.0 < R_BLADE_OUT && inside_blade(n, i, r + 2.0, y) {
            r += 2.0;
        }
        lo = lo.max(l);
        hi = hi.min(r);
    }
    Some((lo, hi))
}

fn blit_icon_onto_pixmap(pm: &mut Pixmap, rgba: &[u8], iw: u32, ih: u32, dx: i32, dy: i32) {
    let pm_w = pm.width();
    let pw = pm_w as i32;
    let ph = pm.height() as i32;
    if (rgba.len() as u64) < u64::from(iw) * u64::from(ih) * 4 {
        return;
    }
    let dst = pm.data_mut();
    for sy in 0..ih as i32 {
        let ty = dy + sy;
        if ty < 0 || ty >= ph {
            continue;
        }
        for sx in 0..iw as i32 {
            let tx = dx + sx;
            if tx < 0 || tx >= pw {
                continue;
            }
            let si = ((sy as u32 * iw + sx as u32) * 4) as usize;
            let a = rgba[si + 3] as u32;
            if a == 0 {
                continue;
            }
            let di = ((ty as u32 * pm_w + tx as u32) * 4) as usize;
            if a == 255 {
                dst[di] = rgba[si];
                dst[di + 1] = rgba[si + 1];
                dst[di + 2] = rgba[si + 2];
                dst[di + 3] = 255;
            } else {
                let inv = 255 - a;
                dst[di] = ((rgba[si] as u32 * a + dst[di] as u32 * inv + 127) / 255) as u8;
                dst[di + 1] =
                    ((rgba[si + 1] as u32 * a + dst[di + 1] as u32 * inv + 127) / 255) as u8;
                dst[di + 2] =
                    ((rgba[si + 2] as u32 * a + dst[di + 2] as u32 * inv + 127) / 255) as u8;
                dst[di + 3] = 255;
            }
        }
    }
}

pub struct WheelRenderOpts<'a> {
    pub presets: &'a [Preset],
    pub active: Option<&'a str>,
    pub hover: HoverTarget,
    pub selected_id: Option<&'a str>,
    pub under_bgra: Option<&'a [u8]>,
    pub bg_rgb: (u8, u8, u8),
    pub light_preview: bool,
    pub hz: Option<u32>,
    pub vrr: bool,
    pub target_side_px: u32,
}

/// Render the Split Arc Blades wheel directly into a `ShmSurface` at `(dst_x, dst_y)` with size
/// `opts.target_side_px × opts.target_side_px`.
#[allow(clippy::too_many_arguments)]
pub fn render_wheel_into_surface(
    surface: &mut ShmSurface,
    dst_x: i32,
    dst_y: i32,
    text: &mut Option<TextEngine>,
    icons: &mut IconLoader,
    opts: &WheelRenderOpts<'_>,
) {
    let side = opts.target_side_px.max(32);
    let Some(mut pm) = Pixmap::new(side, side) else {
        return;
    };
    let eff_scale = side as f32 / SIDE_LOGICAL;
    let s = |v: f32| v * eff_scale;
    let ctr = (side as f32) * 0.5;
    let n = opts.presets.len();

    // 1. Background: screen-under capture (popup) or solid window bg (preview)
    if let Some(src) = opts.under_bgra {
        let dst = pm.data_mut();
        for (d, sp) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            d[0] = sp[2];
            d[1] = sp[1];
            d[2] = sp[0];
            d[3] = 255;
        }
    } else {
        pm.fill(Color::from_rgba8(
            opts.bg_rgb.0,
            opts.bg_rgb.1,
            opts.bg_rgb.2,
            255,
        ));
    }

    // 2. Draw blades + detached outer accent rims + icons
    for (i, pr) in opts.presets.iter().enumerate() {
        let (start, span) = slice_angles(n, i);
        let b_start = start + GAP_DEG * 0.5;
        let b_span = (span - GAP_DEG).max(4.0);
        let mid_rad = (start + span * 0.5) * PI / 180.0;
        let hot = opts.hover == HoverTarget::Slice(i);
        let is_active = opts.active == Some(pr.id.as_str());

        let col = parse_rgb(&pr.colour);
        let is_light = luma(col) > 0.85;
        let base_fill = if is_light { (72, 81, 93) } else { col };
        let rim_col = if is_light {
            (255, 255, 255)
        } else {
            mix_rgb(col, (255, 255, 255), 0.35)
        };
        let fill = if hot {
            mix_rgb(base_fill, (255, 255, 255), 0.14)
        } else {
            base_fill
        };

        let ox = if hot { s(POP_OUT) * mid_rad.cos() } else { 0.0 };
        let oy = if hot { -s(POP_OUT) * mid_rad.sin() } else { 0.0 };
        let b_cx = ctr + ox;
        let b_cy = ctr + oy;

        // Blade body
        let mut pb = PathBuilder::new();
        push_arc(&mut pb, b_cx, b_cy, s(R_BLADE_OUT), b_start, b_span, true);
        push_arc(
            &mut pb,
            b_cx,
            b_cy,
            s(R_BLADE_IN),
            b_start + b_span,
            -b_span,
            false,
        );
        pb.close();
        if let Some(path) = pb.finish() {
            let mut paint = Paint::default();
            paint.set_color_rgba8(fill.0, fill.1, fill.2, 255);
            paint.anti_alias = true;
            pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);

            let mut border = Paint::default();
            border.set_color_rgba8(255, 255, 255, if hot { 68 } else { 30 });
            border.anti_alias = true;
            pm.stroke_path(
                &path,
                &border,
                &Stroke {
                    width: s(1.0).max(1.0),
                    ..Stroke::default()
                },
                Transform::identity(),
                None,
            );
        }

        // Detached outer accent rim arc (+ glow on hovered/active)
        let rim_w = if hot || is_active { 5.0 } else { 4.2 };
        let cap_pad = ((rim_w * 0.5) / R_RIM).to_degrees() + 0.5;
        let r_start = b_start + cap_pad;
        let r_span = (b_span - 2.0 * cap_pad).max(2.0);
        let mut rpb = PathBuilder::new();
        push_arc(&mut rpb, b_cx, b_cy, s(R_RIM), r_start, r_span, true);
        if let Some(rpath) = rpb.finish() {
            if hot || is_active {
                let glows: &[(f32, u8)] = if hot {
                    &[(14.0, 28), (10.5, 52), (7.5, 92)]
                } else {
                    &[(11.0, 22), (8.0, 48)]
                };
                for &(gw, ga) in glows {
                    let mut gp = Paint::default();
                    gp.set_color_rgba8(rim_col.0, rim_col.1, rim_col.2, ga);
                    gp.anti_alias = true;
                    pm.stroke_path(
                        &rpath,
                        &gp,
                        &Stroke {
                            width: s(gw),
                            line_cap: LineCap::Round,
                            ..Stroke::default()
                        },
                        Transform::identity(),
                        None,
                    );
                }
            }
            let mut rp = Paint::default();
            rp.set_color_rgba8(rim_col.0, rim_col.1, rim_col.2, 255);
            rp.anti_alias = true;
            pm.stroke_path(
                &rpath,
                &rp,
                &Stroke {
                    width: s(rim_w),
                    line_cap: LineCap::Round,
                    ..Stroke::default()
                },
                Transform::identity(),
                None,
            );
        }

        // Dashed outer selection indicator (Configurator WheelPreview only)
        if !hot && opts.selected_id == Some(pr.id.as_str()) {
            let r_sel = s(R_RIM + 5.5);
            let mut spb = PathBuilder::new();
            push_arc(
                &mut spb,
                ctr,
                ctr,
                r_sel,
                b_start + 1.5,
                (b_span - 3.0).max(2.0),
                true,
            );
            if let Some(spath) = spb.finish() {
                let mut sp = Paint::default();
                let sc = if opts.light_preview {
                    (17u8, 17u8, 17u8)
                } else {
                    (255u8, 255u8, 255u8)
                };
                sp.set_color_rgba8(sc.0, sc.1, sc.2, 175);
                sp.anti_alias = true;
                let dash = StrokeDash::new(vec![s(6.0), s(4.5)], 0.0);
                pm.stroke_path(
                    &spath,
                    &sp,
                    &Stroke {
                        width: s(2.0).max(1.5),
                        line_cap: LineCap::Round,
                        dash,
                        ..Stroke::default()
                    },
                    Transform::identity(),
                    None,
                );
            }
        }
    }

    // 3. Matte dark center hub + directional white pointer wedge
    let hot_centre = opts.hover == HoverTarget::Centre;
    if let Some(circle) = PathBuilder::from_circle(ctr, ctr, s(R_IN)) {
        let mut hp = Paint::default();
        if hot_centre {
            hp.set_color_rgba8(35, 40, 50, 255);
        } else {
            hp.set_color_rgba8(23, 26, 33, 255);
        }
        hp.anti_alias = true;
        pm.fill_path(&circle, &hp, FillRule::Winding, Transform::identity(), None);

        let mut hb = Paint::default();
        hb.set_color_rgba8(255, 255, 255, if hot_centre { 105 } else { 48 });
        hb.anti_alias = true;
        pm.stroke_path(
            &circle,
            &hb,
            &Stroke {
                width: s(1.2),
                ..Stroke::default()
            },
            Transform::identity(),
            None,
        );
    }
    if let Some(inner_c) = PathBuilder::from_circle(ctr, ctr, s(R_IN - 3.0)) {
        let mut hb2 = Paint::default();
        hb2.set_color_rgba8(255, 255, 255, 22);
        hb2.anti_alias = true;
        pm.stroke_path(
            &inner_c,
            &hb2,
            &Stroke {
                width: s(1.0),
                ..Stroke::default()
            },
            Transform::identity(),
            None,
        );
    }

    // Directional white pointer wedge
    let ptr_idx = match opts.hover {
        HoverTarget::Slice(idx) => Some(idx),
        _ => opts
            .active
            .and_then(|aid| opts.presets.iter().position(|p| p.id == aid)),
    };
    if let Some(idx) = ptr_idx {
        let (p_start, p_span) = slice_angles(n, idx);
        let p_mid = (p_start + p_span * 0.5) * PI / 180.0;
        let ux = p_mid.cos();
        let uy = -p_mid.sin();
        let px = -uy;
        let py = ux;
        let mut pb = PathBuilder::new();
        pb.move_to(ctr + s(R_IN + 6.5) * ux, ctr + s(R_IN + 6.5) * uy);
        pb.line_to(
            ctr + s(R_IN - 5.0) * ux + s(5.5) * px,
            ctr + s(R_IN - 5.0) * uy + s(5.5) * py,
        );
        pb.line_to(
            ctr + s(R_IN - 5.0) * ux - s(5.5) * px,
            ctr + s(R_IN - 5.0) * uy - s(5.5) * py,
        );
        pb.close();
        if let Some(tri) = pb.finish() {
            let mut wp = Paint::default();
            wp.set_color_rgba8(255, 255, 255, 255);
            wp.anti_alias = true;
            pm.fill_path(&tri, &wp, FillRule::Winding, Transform::identity(), None);
        }
    }

    // Precompute blade label layouts so icons & text align identically to wheel.py
    let name_lpx = 9.5 * PT_TO_PX;
    let sub_lpx = 8.0 * PT_TO_PX;
    let hub_lpx = 9.0 * PT_TO_PX;

    #[derive(Clone)]
    struct LabelRow {
        is_title: bool,
        text: String,
        lpx: f32,
        role: FontRole,
        col: (u8, u8, u8),
        y0: f32,
        y1: f32,
        l: f32,
        r: f32,
    }
    struct BladeLayout {
        ox: f32,
        oy: f32,
        icon_cx: f32,
        icon_y0: f32,
        isz: f32,
        fg: (u8, u8, u8),
        dim: (u8, u8, u8),
        show_text: bool,
        rows: Vec<LabelRow>,
    }

    let mut layouts: Vec<BladeLayout> = Vec::with_capacity(n);
    for (i, pr) in opts.presets.iter().enumerate() {
        let (start, span) = slice_angles(n, i);
        let mid_rad = (start + span * 0.5) * PI / 180.0;
        let hot = opts.hover == HoverTarget::Slice(i);
        let col = parse_rgb(&pr.colour);
        let base_fill = if luma(col) > 0.85 { (72, 81, 93) } else { col };
        let fill = if hot {
            mix_rgb(base_fill, (255, 255, 255), 0.14)
        } else {
            base_fill
        };
        let fg = if luma(fill) < 0.55 {
            (255, 255, 255)
        } else {
            (0, 0, 0)
        };
        let dim = mix_rgb(fill, fg, 0.80);
        let ox = if hot { POP_OUT * mid_rad.cos() } else { 0.0 };
        let oy = if hot { -POP_OUT * mid_rad.sin() } else { 0.0 };

        let rr = (R_BLADE_IN + R_BLADE_OUT) * 0.5 + if n <= 4 { 4.0 } else { 9.0 };
        let ax = rr * mid_rad.cos();
        let ay = -rr * mid_rad.sin();
        let isz = if pr.show_text { 24.0 } else { 32.0 };
        let num_prefix = format!("{} | ", i + 1);

        let mut raw_items: Vec<(bool, String, f32, FontRole, (u8, u8, u8))> = if pr.show_text {
            vec![
                (true, pr.name.clone(), name_lpx, FontRole::UiBold, fg),
                (
                    false,
                    short_summary(pr, opts.hz, opts.vrr),
                    sub_lpx,
                    FontRole::UiRegular,
                    dim,
                ),
            ]
        } else {
            Vec::new()
        };

        let compute_rows = |items: &[(bool, String, f32, FontRole, (u8, u8, u8))],
                            eng: &mut Option<TextEngine>|
         -> (Vec<(f32, f32)>, Vec<(f32, f32)>) {
            let hs: Vec<f32> = items
                .iter()
                .map(|(_, _, lpx, role, _)| {
                    if let Some(e) = eng.as_mut() {
                        let (_, _, lh) = e.line_metrics(*lpx, eff_scale, *role);
                        lh as f32 / eff_scale
                    } else {
                        lpx * 1.25
                    }
                })
                .collect();
            let block = isz + if hs.is_empty() { 0.0 } else { 4.0 } + hs.iter().sum::<f32>();
            let mut y = ay - block * 0.5;
            let mut rows = vec![(y, y + isz)];
            y += isz + 4.0;
            for h in hs {
                rows.push((y, y + h));
                y += h;
            }
            let rooms = rows
                .iter()
                .map(|&(a, b)| room_in_blade(n, i, ax, a, b).unwrap_or((ax - 22.0, ax + 22.0)))
                .collect();
            (rows, rooms)
        };

        let (mut rows_y, mut rooms) = compute_rows(&raw_items, text);
        // Word-wrap lines wider than blade room (exact wheel.py logic)
        let mut split = Vec::new();
        for (idx, (is_title, txt, lpx, role, c)) in raw_items.iter().enumerate() {
            let (l, r) = rooms[idx + 1];
            let measure_str = if *is_title {
                format!("{num_prefix}{txt}")
            } else {
                txt.clone()
            };
            let w_logical = text
                .as_mut()
                .map(|e| e.measure_width(&measure_str, *lpx, eff_scale, *role) as f32 / eff_scale)
                .unwrap_or(measure_str.len() as f32 * 6.0);
            if w_logical > (r - l) && txt.contains(' ') {
                let words: Vec<&str> = txt.split(' ').collect();
                let mut best_k = 1usize;
                let mut best_diff = usize::MAX;
                for k in 1..words.len() {
                    let a = words[..k].join(" ").len();
                    let b = words[k..].join(" ").len();
                    let diff = a.abs_diff(b);
                    if diff < best_diff {
                        best_diff = diff;
                        best_k = k;
                    }
                }
                let mut first = words[..best_k].join(" ");
                let mut rest = words[best_k..].join(" ");
                if let Some(s1) = first.strip_suffix(" ·") {
                    first = s1.to_string();
                }
                if let Some(s2) = rest.strip_prefix("· ") {
                    rest = s2.to_string();
                }
                split.push((*is_title, first, *lpx, *role, *c));
                split.push((false, rest, *lpx, *role, *c));
            } else {
                split.push((*is_title, txt.clone(), *lpx, *role, *c));
            }
        }
        if split.len() != raw_items.len() {
            raw_items = split;
            let res = compute_rows(&raw_items, text);
            rows_y = res.0;
            rooms = res.1;
        }

        let (l0, r0) = rooms[0];
        let icon_cx = (l0 + r0) * 0.5;
        let icon_y0 = rows_y[0].0;

        // Draw icon into pixmap
        let isz_px = s(isz).round() as u32;
        let icon_px_x = (ctr + s(ox + icon_cx) - s(isz) * 0.5).round() as i32;
        let icon_px_y = (ctr + s(oy + icon_y0)).round() as i32;
        let mut drew_file = false;
        if let Some(ref fpath) = pr.icon_file {
            let expanded = if let Some(rest) = fpath.strip_prefix("~/") {
                nfua_common_rs::paths::home_dir()
                    .join(rest)
                    .to_string_lossy()
                    .to_string()
            } else {
                fpath.clone()
            };
            let loaded = if crate::model::icon_file_loadable(std::path::Path::new(&expanded)) {
                icons.load(&expanded, isz_px.max(16))
            } else {
                None
            };
            if let Some(ic) = loaded {
                let bx = icon_px_x + (isz_px as i32 - ic.w as i32) / 2;
                let by = icon_px_y + (isz_px as i32 - ic.h as i32) / 2;
                blit_icon_onto_pixmap(&mut pm, &ic.rgba, ic.w, ic.h, bx, by);
                drew_file = true;
            }
        }
        if !drew_file {
            draw_preset_icon(
                &mut pm,
                &pr.icon,
                ctr + s(ox + icon_cx),
                ctr + s(oy + icon_y0 + isz * 0.5),
                s(isz),
                fg,
            );
        }

        let mut lrows = Vec::new();
        for (idx, (is_title, txt, lpx, role, c)) in raw_items.into_iter().enumerate() {
            let (y0, y1) = rows_y[idx + 1];
            let (l, r) = rooms[idx + 1];
            lrows.push(LabelRow {
                is_title,
                text: txt,
                lpx,
                role,
                col: c,
                y0,
                y1,
                l,
                r,
            });
        }

        layouts.push(BladeLayout {
            ox,
            oy,
            icon_cx,
            icon_y0,
            isz,
            fg,
            dim,
            show_text: pr.show_text,
            rows: lrows,
        });
    }

    // 4. Blit tiny-skia RGBA pixmap into ShmSurface BGRA at (dst_x, dst_y)
    let surf_w = surface.width();
    let sw = surf_w as i32;
    let sh = surface.height() as i32;
    let src_data = pm.data();
    let dst_data = surface.pixels_mut();
    for sy in 0..side as i32 {
        let ty = dst_y + sy;
        if ty < 0 || ty >= sh {
            continue;
        }
        for sx in 0..side as i32 {
            let tx = dst_x + sx;
            if tx < 0 || tx >= sw {
                continue;
            }
            let si = ((sy as u32 * side + sx as u32) * 4) as usize;
            let di = ((ty as u32 * surf_w + tx as u32) * 4) as usize;
            dst_data[di] = src_data[si + 2];
            dst_data[di + 1] = src_data[si + 1];
            dst_data[di + 2] = src_data[si];
            dst_data[di + 3] = 255;
        }
    }

    // 5. Crisp FreeType labels over the blitted blades + center hub "× ESC"
    if let Some(eng) = text.as_mut() {
        for (i, lay) in layouts.iter().enumerate() {
            if !lay.show_text {
                let num_s = format!("{}", i + 1);
                let nw = eng.measure_width(&num_s, sub_lpx, eff_scale, FontRole::UiBold);
                let (asc, _desc, lh) = eng.line_metrics(sub_lpx, eff_scale, FontRole::UiBold);
                let tx = dst_x + (ctr + s(lay.ox + lay.icon_cx) - s(lay.isz) * 0.5) as i32 - nw - s(4.0) as i32;
                let ty = dst_y + (ctr + s(lay.oy + lay.icon_y0 + lay.isz * 0.5)) as i32 - lh / 2 + asc;
                surface.draw_text(
                    eng,
                    tx,
                    ty,
                    dst_x + side as i32,
                    &num_s,
                    sub_lpx,
                    eff_scale,
                    FontRole::UiBold,
                    lay.dim,
                );
                continue;
            }
            for row in &lay.rows {
                let bx = dst_x + (ctr + s(lay.ox + row.l)).round() as i32;
                let bw = s(row.r - row.l).round() as i32;
                let by = dst_y + (ctr + s(lay.oy + row.y0)).round() as i32;
                let bh = s(row.y1 - row.y0).round() as i32;
                let (asc, _desc, lh) = eng.line_metrics(row.lpx, eff_scale, row.role);
                let baseline = by + (bh - lh) / 2 + asc;
                if row.is_title {
                    let num_s = format!("{}", i + 1);
                    let bar_s = " | ";
                    let nw = eng.measure_width(&num_s, row.lpx, eff_scale, row.role);
                    let bw_bar = eng.measure_width(bar_s, row.lpx, eff_scale, row.role);
                    let avail = (bw - nw - bw_bar).max(s(8.0) as i32);
                    let nm = eng.elide_right(&row.text, avail, row.lpx, eff_scale, row.role);
                    let tw = nw + bw_bar + eng.measure_width(&nm, row.lpx, eff_scale, row.role);
                    let x0 = bx + (bw - tw) / 2;
                    let bar_col = mix_rgb(
                        if lay.fg == (255, 255, 255) {
                            (80, 80, 80)
                        } else {
                            (180, 180, 180)
                        },
                        row.col,
                        0.55,
                    );
                    surface.draw_text(
                        eng,
                        x0,
                        baseline,
                        bx + bw + 4,
                        &num_s,
                        row.lpx,
                        eff_scale,
                        row.role,
                        row.col,
                    );
                    surface.draw_text(
                        eng,
                        x0 + nw,
                        baseline,
                        bx + bw + 4,
                        bar_s,
                        row.lpx,
                        eff_scale,
                        row.role,
                        bar_col,
                    );
                    surface.draw_text(
                        eng,
                        x0 + nw + bw_bar,
                        baseline,
                        bx + bw + 4,
                        &nm,
                        row.lpx,
                        eff_scale,
                        row.role,
                        row.col,
                    );
                } else {
                    let elided = eng.elide_right(&row.text, bw, row.lpx, eff_scale, row.role);
                    let tw = eng.measure_width(&elided, row.lpx, eff_scale, row.role);
                    let x0 = bx + (bw - tw) / 2;
                    surface.draw_text(
                        eng,
                        x0,
                        baseline,
                        bx + bw + 4,
                        &elided,
                        row.lpx,
                        eff_scale,
                        row.role,
                        row.col,
                    );
                }
            }
        }

        // Center hub "× ESC"
        let hub_fg = if hot_centre {
            (255, 255, 255)
        } else {
            (230, 233, 239)
        };
        let hub_txt = "× ESC";
        let tw = eng.measure_width(hub_txt, hub_lpx, eff_scale, FontRole::UiBold);
        let (asc, _desc, lh) = eng.line_metrics(hub_lpx, eff_scale, FontRole::UiBold);
        surface.draw_text(
            eng,
            dst_x + ctr as i32 - tw / 2,
            dst_y + ctr as i32 - lh / 2 + asc,
            dst_x + side as i32,
            hub_txt,
            hub_lpx,
            eff_scale,
            FontRole::UiBold,
            hub_fg,
        );
    }
}

// ---------------------------------------------------------------------------
// Strict 90° Sharp 3×3 Start Button Previews, Thumbnails & Tile Painter Cells
// ---------------------------------------------------------------------------

pub fn square_spec_rgb(
    spec: &str,
    light_bar: bool,
    off_mode: &str,
    accent: (u8, u8, u8),
) -> Option<(u8, u8, u8)> {
    match spec {
        "base" | "ink" => Some(if light_bar { (0, 0, 0) } else { (255, 255, 255) }),
        "accent" => Some(accent),
        "off" => {
            if off_mode == "dark" {
                Some((0x3a, 0x3a, 0x3a))
            } else {
                None
            }
        }
        other => Some(parse_rgb(other)),
    }
}

/// Draw a strict 90° sharp-corner 20×20 logical px 3×3 pattern thumbnail onto `surface`.
pub fn draw_pattern_thumb(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    size_px: i32,
    pat: &LogoPattern,
    accent: (u8, u8, u8),
) {
    let sz = size_px.max(12) as u32;
    let Some(mut pm) = Pixmap::new(sz, sz) else {
        return;
    };
    // Dark background tile (sharp 90° corners!)
    pm.fill(Color::from_rgba8(0x14, 0x17, 0x1f, 255));
    // Optional glow halo
    if let Some(ref g) = pat.glow {
        if g.strength > 0 {
            let col = if g.colour == "accent" {
                accent
            } else {
                parse_rgb(&g.colour)
            };
            let alpha = ((g.strength as f32 / 120.0).min(0.75) * 255.0) as u8;
            let c = sz as f32 * 0.5;
            if let Some(shader) = RadialGradient::new(
                Point::from_xy(c, c),
                Point::from_xy(c, c),
                sz as f32 * 0.55,
                vec![
                    GradientStop::new(0.0, Color::from_rgba8(col.0, col.1, col.2, alpha)),
                    GradientStop::new(1.0, Color::from_rgba8(col.0, col.1, col.2, 0)),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            ) {
                let mut paint = Paint::default();
                paint.shader = shader;
                if let Some(rect) = tiny_skia::Rect::from_xywh(0.0, 0.0, sz as f32, sz as f32) {
                    pm.fill_rect(rect, &paint, Transform::identity(), None);
                }
            }
        }
    }
    // Blit background + glow onto ShmSurface
    blit_pixmap_to_surface(surface, &pm, x, y);

    // Draw strict 90° sharp 3×3 squares directly on ShmSurface
    let gap = (size_px / 18).max(1);
    let cell = ((size_px * 65 / 100 - 2 * gap) / 3).max(2);
    let total = 3 * cell + 2 * gap;
    let x0 = x + (size_px - total) / 2;
    let y0 = y + (size_px - total) / 2;
    for (i, spec) in pat.squares.iter().enumerate() {
        let Some(col) = square_spec_rgb(spec, false, &pat.off, accent) else {
            continue;
        };
        let r = (i / 3) as i32;
        let c = (i % 3) as i32;
        surface.fill_rect(x0 + c * (cell + gap), y0 + r * (cell + gap), cell, cell, col);
    }
}

/// Draw a Start button preview (Classic/Modern × Small/Medium/Large × Dark/Light) with strict 90°
/// sharp-corner 3×3 logo squares, radial glow, and low-contrast handling.
#[allow(clippy::too_many_arguments)]
pub fn draw_start_button_preview(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    pat: &LogoPattern,
    style: &str,
    bar: &str,
    light_bar: bool,
    scale: f32,
    glow_scale: f32,
    low_contrast: &str,
    accent: (u8, u8, u8),
) {
    let (logo_l, bw_l, bh_l) = start_button_size(style, bar);
    let w = (bw_l as f32 * scale).round() as u32;
    let h = (bh_l as f32 * scale).round() as u32;
    let Some(mut pm) = Pixmap::new(w.max(4), h.max(4)) else {
        return;
    };
    let bar_rgb = if light_bar {
        (0xe6u8, 0xe6, 0xe6)
    } else {
        (0x10u8, 0x10, 0x10)
    };
    pm.fill(Color::from_rgba8(bar_rgb.0, bar_rgb.1, bar_rgb.2, 255));

    if let Some(ref g) = pat.glow {
        if g.strength > 0 && glow_scale > 0.0 {
            let col = if g.colour == "accent" {
                accent
            } else {
                parse_rgb(&g.colour)
            };
            let wf = w as f32;
            let hf = h as f32;
            let rad = (wf * wf + hf * hf).sqrt() * 0.5 * (g.size as f32 / 100.0);
            let alpha = (((g.strength as f32 / 100.0) * glow_scale).clamp(0.0, 1.0) * 255.0) as u8;
            if let Some(shader) = RadialGradient::new(
                Point::from_xy(wf * 0.5, hf * 0.5),
                Point::from_xy(wf * 0.5, hf * 0.5),
                rad.max(1.0),
                vec![
                    GradientStop::new(0.0, Color::from_rgba8(col.0, col.1, col.2, alpha)),
                    GradientStop::new(1.0, Color::from_rgba8(col.0, col.1, col.2, 0)),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            ) {
                let mut paint = Paint::default();
                paint.shader = shader;
                if let Some(rect) = tiny_skia::Rect::from_xywh(0.0, 0.0, wf, hf) {
                    pm.fill_rect(rect, &paint, Transform::identity(), None);
                }
            }
        }
    }
    blit_pixmap_to_surface(surface, &pm, x, y);

    // Strict 90° sharp 3×3 squares (exact starttab.py `draw_button` math)
    let dn = (logo_l as f32 * scale).round() as i32;
    let u = dn as f32 / 16.0;
    let m = (u.round() as i32).max(1);
    let sq = ((4.0 * u).round() as i32).max(1);
    let gap = ((dn - 2 * m - 3 * sq) / 2).max(1);
    let x0 = x + (w as i32 - dn) / 2;
    let y0 = y + (h as i32 - dn) / 2;
    let ink = if light_bar { (0, 0, 0) } else { (255, 255, 255) };

    for (i, spec) in pat.squares.iter().enumerate() {
        let Some(mut col) = square_spec_rgb(spec, light_bar, &pat.off, accent) else {
            continue;
        };
        let r = (i / 3) as i32;
        let c = (i % 3) as i32;
        let sx = x0 + m + c * (sq + gap);
        let sy = y0 + m + r * (sq + gap);
        let low = !matches!(spec.as_str(), "ink" | "base")
            && worst_bar_contrast(col, light_bar) < 1.8;
        if low && low_contrast == "shade" {
            col = shade_for_bar(col, light_bar);
        }
        if low && low_contrast == "outline" && sq >= 4 {
            surface.fill_rect(sx, sy, sq, sq, ink);
            surface.fill_rect(sx + 1, sy + 1, sq - 2, sq - 2, col);
        } else {
            surface.fill_rect(sx, sy, sq, sq, col);
        }
    }
}

/// Render a strict 90° sharp-corner 3×3 logo or full Start button into RGBA8 bytes + (w, h)
/// for headless CLI `--logo-render` without needing an X11 display.
#[allow(clippy::too_many_arguments)]
pub fn render_logo_rgba(
    pat: &LogoPattern,
    size_logical: u32,
    scale: f32,
    light_bar: bool,
    button: bool,
    style: &str,
    bar_size: &str,
    phase: f32,
    low_contrast: &str,
    accent: (u8, u8, u8),
) -> (Vec<u8>, u32, u32) {
    let (logo_l, bw_l, bh_l) = start_button_size(style, bar_size);
    let (w, h, dn) = if button {
        let l = if size_logical > 0 {
            size_logical
        } else {
            logo_l as u32
        };
        (
            ((bw_l as f32 * scale).round() as u32).max(4),
            ((bh_l as f32 * scale).round() as u32).max(4),
            ((l as f32 * scale).round() as i32).max(4),
        )
    } else {
        let px = ((size_logical.max(8) as f32 * scale).round() as u32).max(8);
        (px, px, px as i32)
    };

    let mut rgba = vec![0u8; (w * h * 4) as usize];
    if button {
        let mut pm = Pixmap::new(w, h).unwrap_or_else(|| Pixmap::new(4, 4).unwrap());
        let bar_rgb = if light_bar {
            (0xe6u8, 0xe6, 0xe6)
        } else {
            (0x10u8, 0x10, 0x10)
        };
        pm.fill(Color::from_rgba8(bar_rgb.0, bar_rgb.1, bar_rgb.2, 255));
        let glow_scale = match pat.anim.as_str() {
            "pulse" | "breathe" => 0.45 + 0.55 * (0.5 - 0.5 * (phase * 2.0 * PI).cos()),
            _ => 1.0,
        };
        if let Some(ref g) = pat.glow {
            if g.strength > 0 && glow_scale > 0.0 {
                let col = if g.colour == "accent" {
                    accent
                } else {
                    parse_rgb(&g.colour)
                };
                let wf = w as f32;
                let hf = h as f32;
                let rad = (wf * wf + hf * hf).sqrt() * 0.5 * (g.size as f32 / 100.0);
                let alpha =
                    (((g.strength as f32 / 100.0) * glow_scale).clamp(0.0, 1.0) * 255.0) as u8;
                if let Some(shader) = RadialGradient::new(
                    Point::from_xy(wf * 0.5, hf * 0.5),
                    Point::from_xy(wf * 0.5, hf * 0.5),
                    rad.max(1.0),
                    vec![
                        GradientStop::new(0.0, Color::from_rgba8(col.0, col.1, col.2, alpha)),
                        GradientStop::new(1.0, Color::from_rgba8(col.0, col.1, col.2, 0)),
                    ],
                    SpreadMode::Pad,
                    Transform::identity(),
                ) {
                    let mut paint = Paint::default();
                    paint.shader = shader;
                    if let Some(rect) = tiny_skia::Rect::from_xywh(0.0, 0.0, wf, hf) {
                        pm.fill_rect(rect, &paint, Transform::identity(), None);
                    }
                }
            }
        }
        // Unpremultiply pm into rgba (bg is opaque alpha=255 so premul == straight)
        rgba.copy_from_slice(pm.data());
    }

    let u = dn as f32 / 16.0;
    let m = (u.round() as i32).max(1);
    let sq = ((4.0 * u).round() as i32).max(1);
    let gap = ((dn - 2 * m - 3 * sq) / 2).max(1);
    let x0 = (w as i32 - dn) / 2;
    let y0 = (h as i32 - dn) / 2;
    let ink = if light_bar { (0, 0, 0) } else { (255, 255, 255) };

    let fill_rect = |buf: &mut [u8], rx: i32, ry: i32, rw: i32, rh: i32, col: (u8, u8, u8)| {
        let x1 = rx.max(0).min(w as i32);
        let y1 = ry.max(0).min(h as i32);
        let x2 = (rx + rw).max(0).min(w as i32);
        let y2 = (ry + rh).max(0).min(h as i32);
        for py in y1..y2 {
            for px in x1..x2 {
                let k = ((py as u32 * w + px as u32) * 4) as usize;
                buf[k] = col.0;
                buf[k + 1] = col.1;
                buf[k + 2] = col.2;
                buf[k + 3] = 255;
            }
        }
    };

    for (i, spec) in pat.squares.iter().enumerate() {
        let Some(mut col) = square_spec_rgb(spec, light_bar, &pat.off, accent) else {
            continue;
        };
        let r = (i / 3) as i32;
        let c = (i % 3) as i32;
        let sx = x0 + m + c * (sq + gap);
        let sy = y0 + m + r * (sq + gap);
        let low = !matches!(spec.as_str(), "ink" | "base")
            && worst_bar_contrast(col, light_bar) < 1.8;
        if low && low_contrast == "shade" {
            col = shade_for_bar(col, light_bar);
        }
        if low && low_contrast == "outline" && sq >= 4 {
            fill_rect(&mut rgba, sx, sy, sq, sq, ink);
            fill_rect(&mut rgba, sx + 1, sy + 1, sq - 2, sq - 2, col);
        } else {
            fill_rect(&mut rgba, sx, sy, sq, sq, col);
        }
    }
    (rgba, w, h)
}

/// Draw one 48×48 logical px sharp 90° square of the Start button 3×3 Tile Painter (`LogoCell`).
#[allow(clippy::too_many_arguments)]
pub fn draw_logo_cell(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    sz: i32,
    spec: &str,
    off_mode: &str,
    enabled: bool,
    hovered: bool,
    theme_fg: (u8, u8, u8),
    bg: (u8, u8, u8),
    accent: (u8, u8, u8),
    scale: f32,
) {
    let pad = (1.5 * scale).round() as i32;
    let rx = x + pad;
    let ry = y + pad;
    let rw = (sz - 2 * pad).max(4);
    let rh = rw;
    let blend = |c: (u8, u8, u8)| -> (u8, u8, u8) {
        if enabled {
            c
        } else {
            mix_rgb(bg, c, 0.55)
        }
    };
    let bw = (1.0 * scale).round().max(1.0) as i32;

    if spec == "off" && off_mode != "dark" {
        // Dashed border + center X
        let pen = mix_rgb(bg, theme_fg, if enabled { 0.48 } else { 0.28 });
        let step = (4.0 * scale).round().max(3.0) as i32;
        let mut px = rx;
        while px < rx + rw {
            let seg = (step / 2).min(rx + rw - px);
            surface.fill_rect(px, ry, seg, bw, pen);
            surface.fill_rect(px, ry + rh - bw, seg, bw, pen);
            px += step;
        }
        let mut py = ry;
        while py < ry + rh {
            let seg = (step / 2).min(ry + rh - py);
            surface.fill_rect(rx, py, bw, seg, pen);
            surface.fill_rect(rx + rw - bw, py, bw, seg, pen);
            py += step;
        }
        let xpad = (rw as f32 * 0.36) as i32;
        surface.draw_x_mark(rx, ry, rw, rh, xpad, (1.5 * scale).round().max(1.0) as i32, pen);
    } else if spec == "ink" {
        // Split white / black diagonal tile
        let w_col = blend((255, 255, 255));
        let b_col = blend((24, 24, 24));
        surface.fill_rect(rx, ry, rw, rh, w_col);
        for dy in 0..rh {
            let start_x = rw - 1 - dy;
            if start_x < rw {
                surface.fill_rect(rx + start_x, ry + dy, rw - start_x, 1, b_col);
            }
        }
        surface.stroke_rect(rx, ry, rw, rh, bw, (128, 128, 128));
    } else if spec == "base" {
        let fill = blend((208, 214, 224));
        surface.fill_rect(rx, ry, rw, rh, fill);
        surface.stroke_rect(rx, ry, rw, rh, bw, (128, 128, 128));
        // Center dot
        let dot_r = (3.0 * scale).round().max(2.0) as i32;
        let cx = rx + rw / 2;
        let cy = ry + rh / 2;
        let dot_col = blend((90, 98, 112));
        for dy in -dot_r..=dot_r {
            for dx in -dot_r..=dot_r {
                if dx * dx + dy * dy <= dot_r * dot_r {
                    surface.fill_rect(cx + dx, cy + dy, 1, 1, dot_col);
                }
            }
        }
    } else {
        let raw = square_spec_rgb(spec, false, off_mode, accent).unwrap_or(accent);
        let fill = blend(raw);
        surface.fill_rect(rx, ry, rw, rh, fill);
        let border = if luma(raw) < 0.35 {
            (255, 255, 255)
        } else {
            (85, 85, 85)
        };
        surface.stroke_rect(rx, ry, rw, rh, bw, border);
        if spec == "accent" {
            let inset = (4.0 * scale).round() as i32;
            let ib = (1.5 * scale).round().max(1.0) as i32;
            surface.stroke_rect(
                rx + inset,
                ry + inset,
                (rw - 2 * inset).max(2),
                (rh - 2 * inset).max(2),
                ib,
                mix_rgb(fill, (255, 255, 255), 0.67),
            );
        }
    }
    if hovered && enabled {
        surface.stroke_rect(x, y, sz, sz, (1.5 * scale).round().max(1.0) as i32, accent);
    }
}

pub fn blit_pixmap_to_surface(surface: &mut ShmSurface, pm: &Pixmap, dst_x: i32, dst_y: i32) {
    let pm_w = pm.width();
    let surf_w = surface.width();
    let pw = pm_w as i32;
    let ph = pm.height() as i32;
    let sw = surf_w as i32;
    let sh = surface.height() as i32;
    let src = pm.data();
    let dst = surface.pixels_mut();
    for sy in 0..ph {
        let ty = dst_y + sy;
        if ty < 0 || ty >= sh {
            continue;
        }
        for sx in 0..pw {
            let tx = dst_x + sx;
            if tx < 0 || tx >= sw {
                continue;
            }
            let si = ((sy as u32 * pm_w + sx as u32) * 4) as usize;
            let di = ((ty as u32 * surf_w + tx as u32) * 4) as usize;
            let a = src[si + 3] as u32;
            if a == 255 {
                dst[di] = src[si + 2];
                dst[di + 1] = src[si + 1];
                dst[di + 2] = src[si];
                dst[di + 3] = 255;
            } else if a > 0 {
                // tiny-skia uses premultiplied RGBA
                let inv = 255 - a;
                let r = (src[si] as u32 + (dst[di + 2] as u32 * inv + 127) / 255).min(255) as u8;
                let g =
                    (src[si + 1] as u32 + (dst[di + 1] as u32 * inv + 127) / 255).min(255) as u8;
                let b = (src[si + 2] as u32 + (dst[di] as u32 * inv + 127) / 255).min(255) as u8;
                dst[di] = b;
                dst[di + 1] = g;
                dst[di + 2] = r;
                dst[di + 3] = 255;
            }
        }
    }
}

/// Draw a rounded rectangle fill + optional 1px border using tiny-skia onto `surface`.
#[allow(clippy::too_many_arguments)]
pub fn draw_rounded_box(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: f32,
    fill: (u8, u8, u8),
    border: Option<(u8, u8, u8)>,
    border_w: f32,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let Some(mut pm) = Pixmap::new(w as u32, h as u32) else {
        return;
    };
    let r = radius.min(w as f32 * 0.5).min(h as f32 * 0.5).max(0.0);
    let build_rr = |inset: f32| -> Option<tiny_skia::Path> {
        let x0 = inset;
        let y0 = inset;
        let x1 = w as f32 - inset;
        let y1 = h as f32 - inset;
        let cr = (r - inset).max(0.0);
        let k = cr * 0.552_284_8;
        let mut pb = PathBuilder::new();
        pb.move_to(x0 + cr, y0);
        pb.line_to(x1 - cr, y0);
        if cr > 0.1 {
            pb.cubic_to(x1 - cr + k, y0, x1, y0 + cr - k, x1, y0 + cr);
        }
        pb.line_to(x1, y1 - cr);
        if cr > 0.1 {
            pb.cubic_to(x1, y1 - cr + k, x1 - cr + k, y1, x1 - cr, y1);
        }
        pb.line_to(x0 + cr, y1);
        if cr > 0.1 {
            pb.cubic_to(x0 + cr - k, y1, x0, y1 - cr + k, x0, y1 - cr);
        }
        pb.line_to(x0, y0 + cr);
        if cr > 0.1 {
            pb.cubic_to(x0, y0 + cr - k, x0 + cr - k, y0, x0 + cr, y0);
        }
        pb.close();
        pb.finish()
    };
    if let Some(path) = build_rr(0.0) {
        let mut paint = Paint::default();
        paint.set_color_rgba8(fill.0, fill.1, fill.2, 255);
        paint.anti_alias = true;
        pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
    if let Some(bc) = border {
        if let Some(path) = build_rr(border_w * 0.5) {
            let mut bp = Paint::default();
            bp.set_color_rgba8(bc.0, bc.1, bc.2, 255);
            bp.anti_alias = true;
            pm.stroke_path(
                &path,
                &bp,
                &Stroke {
                    width: border_w.max(1.0),
                    ..Stroke::default()
                },
                Transform::identity(),
                None,
            );
        }
    }
    blit_pixmap_to_surface(surface, &pm, x, y);
}

/// Draw an antialiased filled circle (for preset colour swatches) onto `surface`.
pub fn draw_circle(
    surface: &mut ShmSurface,
    cx: f32,
    cy: f32,
    radius: f32,
    fill: (u8, u8, u8),
    border: Option<(u8, u8, u8)>,
) {
    let sz = (radius * 2.0 + 4.0).ceil() as u32;
    let Some(mut pm) = Pixmap::new(sz, sz) else {
        return;
    };
    let c = sz as f32 * 0.5;
    if let Some(path) = PathBuilder::from_circle(c, c, radius) {
        let mut paint = Paint::default();
        paint.set_color_rgba8(fill.0, fill.1, fill.2, 255);
        paint.anti_alias = true;
        pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        if let Some(bc) = border {
            let mut bp = Paint::default();
            bp.set_color_rgba8(bc.0, bc.1, bc.2, 255);
            bp.anti_alias = true;
            pm.stroke_path(
                &path,
                &bp,
                &Stroke {
                    width: 1.0,
                    ..Stroke::default()
                },
                Transform::identity(),
                None,
            );
        }
    }
    blit_pixmap_to_surface(
        surface,
        &pm,
        (cx - c).round() as i32,
        (cy - c).round() as i32,
    );
}

#[cfg(test)]
mod chaos_tests {
    use super::*;

    #[test]
    fn test_blit_icon_ignores_short_buffers_and_offscreen() {
        let mut pm = Pixmap::new(8, 8).expect("pixmap");
        // Claims 4x4 but carries only one pixel: must not index out of bounds.
        blit_icon_onto_pixmap(&mut pm, &[255, 0, 0, 255], 4, 4, 0, 0);
        assert!(pm.data().iter().all(|&b| b == 0));
        let red = [255u8, 0, 0, 255].repeat(16);
        blit_icon_onto_pixmap(&mut pm, &red, 4, 4, -100, 50);
        assert!(pm.data().iter().all(|&b| b == 0), "fully off-pixmap blit is a no-op");
        blit_icon_onto_pixmap(&mut pm, &red, 4, 4, 6, 6);
        assert_eq!(&pm.data()[(7 * 8 + 7) * 4..(7 * 8 + 7) * 4 + 4], &[255, 0, 0, 255]);
    }
}
