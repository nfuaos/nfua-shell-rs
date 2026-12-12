//! Live scrolling 60-second resource graph renderer matching `nfua_resmon/ui/graph.py`.
//!
//! Renders directly into a BGRA32 `ShmSurface` with crisp gridlines, translucent
//! area fills (alpha = 60), anti-aliased/thick polylines, and FreeType labels.

use std::collections::VecDeque;

use nfua_common_rs::i18n;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

use crate::palette::{ColorKey, Palette, Rgb};

pub const SPAN: usize = 60;
const NICE: &[f64] = &[1.0, 1.2, 1.5, 2.0, 2.5, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0];

/// Next "nice" auto-scale ceiling (`1, 1.2, 1.5, 2, 2.5, 3, 4, 5, 6, 8 x 10^n`).
pub fn nice_max(v: f64, floor: f64) -> f64 {
    let val = v.max(floor).max(1e-9);
    let mut p = 1.0;
    while p * 10.0 <= val {
        p *= 10.0;
    }
    while p > val {
        p /= 10.0;
    }
    for &n in NICE {
        if n * p >= val {
            return n * p;
        }
    }
    10.0 * p
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphSize {
    Large,
    Medium,
    Small,
}

impl GraphSize {
    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "large" => Some(Self::Large),
            "medium" => Some(Self::Medium),
            "small" => Some(Self::Small),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Large => "large",
            Self::Medium => "medium",
            Self::Small => "small",
        }
    }

    pub fn logical_height(self) -> i32 {
        match self {
            Self::Large => 150 + 34,
            Self::Medium => 100 + 34,
            Self::Small => 64 + 34,
        }
    }
}

pub struct GraphSeries<'a> {
    pub data: &'a VecDeque<f64>,
    pub color: ColorKey,
    pub fill: bool,
}

pub struct GraphSpec<'a> {
    pub title: String,
    pub value_text: Option<String>,
    pub series: Vec<GraphSeries<'a>>,
    pub auto_scale: bool,
    pub floor: f64,
    pub fmt_top: fn(f64) -> String,
}

pub fn fmt_pct_top(_top: f64) -> String {
    "100%".to_string()
}

pub fn fmt_bytes_top(top: f64) -> String {
    crate::format::bps_text(top)
}

pub fn fmt_bits_top(top: f64) -> String {
    crate::format::bits(top)
}

pub fn fmt_faults_top(top: f64) -> String {
    format!("{} Hard Faults/sec", crate::format::n0(top))
}

pub fn fmt_n0_top(top: f64) -> String {
    crate::format::n0(top)
}

pub fn fmt_n2_top(top: f64) -> String {
    crate::format::n2(top)
}

#[derive(Debug, Clone, Copy)]
pub struct ClipRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl ClipRect {
    pub fn x1(self) -> i32 {
        self.x + self.w
    }
    pub fn y1(self) -> i32 {
        self.y + self.h
    }
    pub fn intersect(self, o: Self) -> Self {
        let x0 = self.x.max(o.x);
        let y0 = self.y.max(o.y);
        let x1 = self.x1().min(o.x1());
        let y1 = self.y1().min(o.y1());
        Self {
            x: x0,
            y: y0,
            w: (x1 - x0).max(0),
            h: (y1 - y0).max(0),
        }
    }
}

fn fill_rect_clipped(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, rgb: Rgb, clip: ClipRect) {
    let r = ClipRect { x, y, w, h }.intersect(clip);
    if r.w > 0 && r.h > 0 {
        surf.fill_rect(r.x, r.y, r.w, r.h, rgb);
    }
}

fn blend_pixel(
    buf: &mut [u8],
    dims: (usize, i32, i32),
    pos: (i32, i32),
    rgb: Rgb,
    alpha: u8,
    clip: ClipRect,
) {
    let (stride, bw, bh) = dims;
    let (x, y) = pos;
    if x < clip.x || x >= clip.x1() || y < clip.y || y >= clip.y1() || x < 0 || y < 0 || x >= bw || y >= bh {
        return;
    }
    let off = (y as usize * stride + x as usize) * 4;
    if alpha == 255 {
        buf[off] = rgb.2;
        buf[off + 1] = rgb.1;
        buf[off + 2] = rgb.0;
        buf[off + 3] = 255;
    } else {
        let au = alpha as u32;
        let inv = 255 - au;
        buf[off] = ((rgb.2 as u32 * au + buf[off] as u32 * inv + 127) / 255) as u8;
        buf[off + 1] = ((rgb.1 as u32 * au + buf[off + 1] as u32 * inv + 127) / 255) as u8;
        buf[off + 2] = ((rgb.0 as u32 * au + buf[off + 2] as u32 * inv + 127) / 255) as u8;
        buf[off + 3] = 255;
    }
}

fn draw_line_clipped(
    surf: &mut ShmSurface,
    p0: (f32, f32),
    p1: (f32, f32),
    thickness: i32,
    rgb: Rgb,
    clip: ClipRect,
) {
    let (x0, y0) = p0;
    let (x1, y1) = p1;
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let dx = x1 - x0;
    let dy = y1 - y0;
    let steps = dx.abs().max(dy.abs()).ceil().max(1.0) as i32;
    let half_lo = -(thickness / 2);
    let half_hi = half_lo + thickness;
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let px = (x0 + dx * t).round() as i32;
        let py = (y0 + dy * t).round() as i32;
        for oy in half_lo..half_hi {
            for ox in half_lo..half_hi {
                blend_pixel(buf, (stride, bw, bh), (px + ox, py + oy), rgb, 255, clip);
            }
        }
    }
}

/// Fill the area under a monotone-X polyline down to `bottom_y` with translucent `alpha`.
fn fill_under_polyline(
    surf: &mut ShmSurface,
    pts: &[(f32, f32)],
    bottom_y: i32,
    rgb: Rgb,
    alpha: u8,
    clip: ClipRect,
) {
    if pts.len() < 2 {
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let au = alpha as u32;
    let inv = 255 - au;
    let sb = rgb.2 as u32 * au;
    let sg = rgb.1 as u32 * au;
    let sr = rgb.0 as u32 * au;

    let min_x = (pts[0].0.floor() as i32).max(clip.x).max(0);
    let max_x = (pts[pts.len() - 1].0.ceil() as i32).min(clip.x1() - 1).min(bw - 1);
    let y_bot = bottom_y.min(clip.y1() - 1).min(bh - 1);
    if min_x > max_x || y_bot < clip.y {
        return;
    }

    let mut seg = 0usize;
    for x in min_x..=max_x {
        let xf = x as f32;
        while seg + 2 < pts.len() && pts[seg + 1].0 < xf {
            seg += 1;
        }
        let (ax, ay) = pts[seg];
        let (bx, by) = pts[seg + 1];
        let y_top_f = if (bx - ax).abs() > 1e-4 {
            let t = ((xf - ax) / (bx - ax)).clamp(0.0, 1.0);
            ay + (by - ay) * t
        } else {
            ay.min(by)
        };
        let y_top = (y_top_f.round() as i32).max(clip.y).max(0);
        if y_top > y_bot {
            continue;
        }
        for y in y_top..=y_bot {
            let off = (y as usize * stride + x as usize) * 4;
            buf[off] = ((sb + buf[off] as u32 * inv + 127) / 255) as u8;
            buf[off + 1] = ((sg + buf[off + 1] as u32 * inv + 127) / 255) as u8;
            buf[off + 2] = ((sr + buf[off + 2] as u32 * inv + 127) / 255) as u8;
            buf[off + 3] = 255;
        }
    }
}

/// Draw a single clipped text line aligned vertically inside `[y, y+h)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_text_clipped_vcenter(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    h: i32,
    clip: ClipRect,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    rgb: Rgb,
) {
    if s.is_empty() || clip.w <= 0 || clip.h <= 0 {
        return;
    }
    if y + h <= clip.y || y >= clip.y1() {
        return;
    }
    let (ascent, descent, _lh) = text.line_metrics(logical_px, scale, role);
    let baseline = y + (h + ascent - descent) / 2;
    let bw = surf.width();
    let bh = surf.height();

    // Fast path when vertically unclipped
    if y >= clip.y && y + h <= clip.y1() && x >= clip.x {
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            x,
            baseline,
            clip.x1(),
            s,
            logical_px,
            scale,
            role,
            rgb,
        );
        return;
    }

    // General clipped path (handles scroll clipping on top/bottom/left/right).
    // The glyphs are drawn into a scratch strip that starts as a copy of the real
    // background, so anti-aliased edge pixels blend against the same colour as on
    // the fast path (a zeroed strip blended them against black: dark halos that
    // made partly scrolled rows look bold on light backgrounds).
    let layout_w = text.layout_line(s, logical_px, scale, role).width_phys;
    let tmp_h = h.max(1);
    let tmp_w = (layout_w + 8).max(1);
    let stride = bw as usize;
    let in_dst = |dx: i32, dy: i32| dx >= 0 && dx < bw as i32 && dy >= 0 && dy < bh as i32;
    let mut tmp = vec![0u8; (tmp_w * tmp_h * 4) as usize];
    {
        let dst = surf.pixels();
        for row in 0..tmp_h {
            for col in 0..tmp_w {
                let (dx, dy) = (x + col, y + row);
                if !in_dst(dx, dy) {
                    continue;
                }
                let soff = (row as usize * tmp_w as usize + col as usize) * 4;
                let doff = (dy as usize * stride + dx as usize) * 4;
                tmp[soff..soff + 4].copy_from_slice(&dst[doff..doff + 4]);
            }
        }
    }
    let local_base = (h + ascent - descent) / 2;
    text.draw_line_bgra(
        &mut tmp,
        tmp_w as u32,
        tmp_h as u32,
        0,
        local_base,
        tmp_w,
        s,
        logical_px,
        scale,
        role,
        rgb,
    );
    let dst = surf.pixels_mut();
    for row in 0..tmp_h {
        let dy = y + row;
        if dy < clip.y || dy >= clip.y1() {
            continue;
        }
        for col in 0..tmp_w {
            let dx = x + col;
            if dx < clip.x || dx >= clip.x1() || !in_dst(dx, dy) {
                continue;
            }
            let soff = (row as usize * tmp_w as usize + col as usize) * 4;
            let doff = (dy as usize * stride + dx as usize) * 4;
            dst[doff..doff + 3].copy_from_slice(&tmp[soff..soff + 3]);
            dst[doff + 3] = 255;
        }
    }
}

/// Render a complete Resource Monitor graph at `(x, y, w, h)` clipped to `clip`.
#[allow(clippy::too_many_arguments)]
pub fn render_graph(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    clip: ClipRect,
    spec: &GraphSpec<'_>,
) {
    let bounds = ClipRect { x, y, w, h }.intersect(clip);
    if bounds.w <= 0 || bounds.h <= 0 {
        return;
    }
    let px = |v: i32| ((v as f32) * scale).round() as i32;
    let lh = px(16).max(12);
    let font_px = 11.0f32;

    fill_rect_clipped(surf, x, y, w, h, pal.window, bounds);

    // Compute scale top
    let top = if spec.auto_scale {
        let mut peak = 0.0f64;
        for ser in &spec.series {
            let skip = ser.data.len().saturating_sub(SPAN);
            for &v in ser.data.iter().skip(skip) {
                if v > peak {
                    peak = v;
                }
            }
        }
        nice_max(peak * 1.05, spec.floor)
    } else {
        100.0
    };

    // Header line: title (+ current value) on left, top-scale label on right
    let right_lbl = (spec.fmt_top)(top);
    let right_w = text.measure_width(&right_lbl, font_px, scale, FontRole::UiRegular);
    let title_full = match &spec.value_text {
        Some(vt) => format!("{}   {}", spec.title, vt),
        None => spec.title.clone(),
    };
    let tw = (w - right_w - px(10)).max(0);
    let title_elided = text.elide_right(&title_full, tw, font_px, scale, FontRole::UiRegular);
    draw_text_clipped_vcenter(
        surf,
        text,
        x + px(2),
        y,
        lh,
        ClipRect { x: x + px(2), y, w: tw, h: lh }.intersect(bounds),
        &title_elided,
        font_px,
        scale,
        FontRole::UiRegular,
        pal.graph_text,
    );
    draw_text_clipped_vcenter(
        surf,
        text,
        x + w - px(2) - right_w,
        y,
        lh,
        bounds,
        &right_lbl,
        font_px,
        scale,
        FontRole::UiRegular,
        pal.graph_text,
    );

    // Plot area
    let plot_x = x + px(1);
    let plot_y = y + lh + px(1);
    let plot_w = (w - px(2)).max(2);
    let plot_h = (h - 2 * lh - px(2)).max(2);
    let grid_t = (px(1) / 2).max(1);

    fill_rect_clipped(surf, plot_x, plot_y, plot_w, plot_h, pal.graph_bg, bounds);

    // 9 horizontal gridlines, 5 vertical gridlines
    for i in 1..10 {
        let gy = plot_y + (plot_h * i) / 10;
        fill_rect_clipped(surf, plot_x, gy, plot_w, grid_t, pal.graph_grid, bounds);
    }
    for i in 1..6 {
        let gx = plot_x + (plot_w * i) / 6;
        fill_rect_clipped(surf, gx, plot_y, grid_t, plot_h, pal.graph_grid, bounds);
    }

    // Series fill + stroke clipped to inner plot rect
    let inner = ClipRect {
        x: plot_x + 1,
        y: plot_y + 1,
        w: (plot_w - 2).max(0),
        h: (plot_h - 2).max(0),
    }
    .intersect(bounds);

    if inner.w > 1 && inner.h > 1 {
        let step = (plot_w - 2) as f32 / (SPAN - 1) as f32;
        let inner_right = (plot_x + plot_w - 1) as f32;
        let inner_bottom = (plot_y + plot_h - 1) as f32;
        let inner_h = (plot_h - 2) as f32;
        let stroke_w = scale.round().max(1.0) as i32;

        for ser in &spec.series {
            let skip = ser.data.len().saturating_sub(SPAN);
            let count = ser.data.len() - skip;
            if count < 2 {
                continue;
            }
            let x0 = inner_right - step * (count - 1) as f32;
            let mut pts = Vec::with_capacity(count);
            for (i, &val) in ser.data.iter().skip(skip).enumerate() {
                let norm = if top > 0.0 {
                    (val / top).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                pts.push((x0 + step * i as f32, inner_bottom - inner_h * norm));
            }
            let col = pal.color(ser.color);
            if ser.fill {
                fill_under_polyline(surf, &pts, plot_y + plot_h - 2, col, 60, inner);
            }
            for pair in pts.windows(2) {
                draw_line_clipped(surf, pair[0], pair[1], stroke_w, col, inner);
            }
        }
    }

    // Frame outline (1px)
    fill_rect_clipped(surf, plot_x, plot_y, plot_w, grid_t, pal.graph_frame, bounds);
    fill_rect_clipped(surf, plot_x, plot_y + plot_h - grid_t, plot_w, grid_t, pal.graph_frame, bounds);
    fill_rect_clipped(surf, plot_x, plot_y, grid_t, plot_h, pal.graph_frame, bounds);
    fill_rect_clipped(surf, plot_x + plot_w - grid_t, plot_y, grid_t, plot_h, pal.graph_frame, bounds);

    // Bottom labels: "60 Seconds" left, "0" right
    let bot_y = y + h - lh;
    draw_text_clipped_vcenter(
        surf,
        text,
        x + px(2),
        bot_y,
        lh,
        bounds,
        i18n::tr("60 Seconds"),
        font_px,
        scale,
        FontRole::UiRegular,
        pal.graph_text,
    );
    let zero_w = text.measure_width("0", font_px, scale, FontRole::UiRegular);
    draw_text_clipped_vcenter(
        surf,
        text,
        x + w - px(2) - zero_w,
        bot_y,
        lh,
        bounds,
        "0",
        font_px,
        scale,
        FontRole::UiRegular,
        pal.graph_text,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_nice_max() {
        assert!((nice_max(0.0, 100.0) - 100.0).abs() < 1e-6);
        assert!((nice_max(105.0, 100.0) - 120.0).abs() < 1e-6);
        assert!((nice_max(28.0 * 1024.0 * 1024.0, 100.0) - 30.0 * 1_000_000.0).abs() < 1e-3);
        assert!((nice_max(1.01, 1.0) - 1.2).abs() < 1e-6);
    }

    /// Text clipped at the top / bottom of a table (a partly scrolled row) must look
    /// exactly like the same text drawn unclipped: no dark anti-aliasing halo from a
    /// black scratch buffer (light theme rows used to look bold).
    #[test]
    fn test_clipped_text_blends_against_real_background() {
        use nfua_common_rs::text::TextMode;
        let Some(mut text) = TextEngine::new(None) else {
            return; // no fonts on this machine: nothing to compare
        };
        text.set_mode(TextMode::Smooth);
        let (w, h) = (400i32, 40i32);
        let white = (255u8, 255u8, 255u8);
        let ink = (0u8, 0u8, 0u8);
        let s = "2.1.330 719783 24,866";

        let mut full = ShmSurface::new_offscreen(w as u32, h as u32);
        full.fill_rect(0, 0, w, h, white);
        let all = ClipRect { x: 0, y: 0, w, h };
        draw_text_clipped_vcenter(&mut full, &mut text, 4, 2, 36, all, s, 12.0, 2.0, FontRole::UiRegular, ink);

        // Same text, but the row's bottom 6 px fall outside the clip -> general path.
        let mut part = ShmSurface::new_offscreen(w as u32, h as u32);
        part.fill_rect(0, 0, w, h, white);
        let clip = ClipRect { x: 0, y: 0, w, h: 32 };
        draw_text_clipped_vcenter(&mut part, &mut text, 4, 2, 36, clip, s, 12.0, 2.0, FontRole::UiRegular, ink);

        let (a, b) = (full.pixels(), part.pixels());
        let mut grey = 0usize;
        for yy in 0..32usize {
            for xx in 0..w as usize {
                let o = (yy * w as usize + xx) * 4;
                assert_eq!(&a[o..o + 3], &b[o..o + 3], "pixel ({xx},{yy}) differs between clipped and unclipped text");
                if a[o] != 0 && a[o] != 255 {
                    grey += 1;
                }
            }
        }
        assert!(grey > 0, "smooth mode should produce anti-aliased edge pixels");
        // Below the clip the background is untouched.
        for yy in 32..h as usize {
            for xx in 0..w as usize {
                let o = (yy * w as usize + xx) * 4;
                assert_eq!(&b[o..o + 3], &[255, 255, 255]);
            }
        }
    }
}
