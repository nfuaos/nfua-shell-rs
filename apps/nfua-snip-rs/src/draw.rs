//! Pixel-perfect 200% HiDPI rendering for the Snip overlay, zoomed color picker loupe,
//! countdown pill, toast notification, and shared AA drawing primitives.

use nfua_common_rs::i18n;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

/// Selection border colors matching the Python reference 1:1.
pub const COL_QUICK: (u8, u8, u8) = (0x3d, 0xae, 0xe9); // #3daee9
pub const COL_EDIT: (u8, u8, u8) = (0xff, 0xd8, 0x00); // #ffd800
pub const COL_TEXT: (u8, u8, u8) = (0x16, 0xc6, 0x0c); // #16c60c

/// Logical UI font size matching Qt 10pt Arial (`~12.5` logical px -> crisp 1:1 height at 200%).
pub const UI_FONT_PX: f32 = 12.5;

/// Axis-aligned pixel rectangle `(x, y, w, h)` in physical device pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PxRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl PxRect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn is_empty(self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    pub fn contains(self, px: i32, py: i32) -> bool {
        !self.is_empty()
            && px >= self.x
            && px < self.x + self.w
            && py >= self.y
            && py < self.y + self.h
    }

    pub fn right(self) -> i32 {
        self.x + self.w
    }

    pub fn bottom(self) -> i32 {
        self.y + self.h
    }

    pub fn expand(self, m: i32) -> Self {
        if self.is_empty() {
            return self;
        }
        Self {
            x: self.x - m,
            y: self.y - m,
            w: self.w + 2 * m,
            h: self.h + 2 * m,
        }
    }

    pub fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = self.right().max(other.right());
        let y1 = self.bottom().max(other.bottom());
        Self::new(x0, y0, x1 - x0, y1 - y0)
    }

    pub fn clamp(self, max_w: i32, max_h: i32) -> Self {
        let x0 = self.x.clamp(0, max_w);
        let y0 = self.y.clamp(0, max_h);
        let x1 = self.right().clamp(0, max_w);
        let y1 = self.bottom().clamp(0, max_h);
        Self::new(x0, y0, (x1 - x0).max(0), (y1 - y0).max(0))
    }
}

/// Clickable hit targets on the overlay top hint bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintAction {
    PickColor,
    Fullscreen,
    WindowMode,
    TextMode,
    ToggleBar,
    Delay3,
    Cancel,
}

/// Active overlay mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayMode {
    Region,
    Window,
    TextOcr,
    ColorPicker,
}

/// Which mouse button initiated the current drag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragButton {
    Left,
    Right,
    Middle,
}

/// Format an RGB color in the 3-format cycle:
/// `0 = #RRGGBB`, `1 = rgb(r, g, b)`, `2 = hsl(h, s%, l%)` (matching Python `format_color` 1:1).
pub fn format_color(r: u8, g: u8, b: u8, fmt_idx: u8) -> String {
    match fmt_idx % 3 {
        0 => format!("#{r:02X}{g:02X}{b:02X}"),
        1 => format!("rgb({r}, {g}, {b})"),
        _ => {
            let rf = f64::from(r) / 255.0;
            let gf = f64::from(g) / 255.0;
            let bf = f64::from(b) / 255.0;
            let mx = rf.max(gf).max(bf);
            let mn = rf.min(gf).min(bf);
            let l = (mx + mn) * 0.5;
            let d = mx - mn;
            let (h, s) = if d == 0.0 {
                (0.0, 0.0)
            } else {
                let s = d / (1.0 - (2.0 * l - 1.0).abs());
                let mut h = if (mx - rf).abs() < 1e-12 {
                    ((gf - bf) / d).rem_euclid(6.0)
                } else if (mx - gf).abs() < 1e-12 {
                    (bf - rf) / d + 2.0
                } else {
                    (rf - gf) / d + 4.0
                };
                h *= 60.0;
                (h, s)
            };
            let hi = (h.round() as i32).rem_euclid(360);
            let si = (s * 100.0).round() as i32;
            let li = (l * 100.0).round() as i32;
            format!("hsl({hi}, {si}%, {li}%)")
        }
    }
}

/// Alpha-blend a rounded rectangle onto `surface` using smooth analytic corner AA.
#[allow(clippy::too_many_arguments)]
pub fn fill_rounded_rect_alpha(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: f32,
    rgb: (u8, u8, u8),
    alpha: u8,
) {
    if w <= 0 || h <= 0 || alpha == 0 {
        return;
    }
    let bw = surface.width() as i32;
    let bh = surface.height() as i32;
    let x0 = x.max(0).min(bw);
    let y0 = y.max(0).min(bh);
    let x1 = (x + w).max(0).min(bw);
    let y1 = (y + h).max(0).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let r = radius.max(0.0).min((w.min(h) as f32) * 0.5);
    if r < 0.5 {
        surface.blend_rect(x0, y0, x1 - x0, y1 - y0, rgb, alpha);
        return;
    }

    let stride = surface.width() as usize;
    let buf = surface.pixels_mut();
    let fx0 = x as f32;
    let fy0 = y as f32;
    let fx1 = (x + w) as f32;
    let fy1 = (y + h) as f32;
    let ri = r.ceil() as i32;

    for py in y0..y1 {
        let cy = py as f32 + 0.5;
        let in_y_mid = py >= y + ri && py < y + h - ri;
        let row_off = (py as usize) * stride;
        for px in x0..x1 {
            let cov = if in_y_mid || (px >= x + ri && px < x + w - ri) {
                1.0f32
            } else {
                let cx = px as f32 + 0.5;
                let dx = if cx < fx0 + r {
                    (fx0 + r) - cx
                } else if cx > fx1 - r {
                    cx - (fx1 - r)
                } else {
                    0.0
                };
                let dy = if cy < fy0 + r {
                    (fy0 + r) - cy
                } else if cy > fy1 - r {
                    cy - (fy1 - r)
                } else {
                    0.0
                };
                let dist = (dx * dx + dy * dy).sqrt() - r;
                (0.5 - dist).clamp(0.0, 1.0)
            };
            if cov <= 0.0 {
                continue;
            }
            let eff_a = ((alpha as f32 * cov).round() as u32).min(255);
            if eff_a == 0 {
                continue;
            }
            let off = (row_off + px as usize) * 4;
            if eff_a == 255 {
                buf[off] = rgb.2;
                buf[off + 1] = rgb.1;
                buf[off + 2] = rgb.0;
                buf[off + 3] = 255;
            } else {
                let inv = 255 - eff_a;
                buf[off] = ((rgb.2 as u32 * eff_a + buf[off] as u32 * inv + 127) / 255) as u8;
                buf[off + 1] =
                    ((rgb.1 as u32 * eff_a + buf[off + 1] as u32 * inv + 127) / 255) as u8;
                buf[off + 2] =
                    ((rgb.0 as u32 * eff_a + buf[off + 2] as u32 * inv + 127) / 255) as u8;
                buf[off + 3] = 255;
            }
        }
    }
}

/// Stroke a rounded rectangle border onto `surface` with smooth corner AA.
#[allow(clippy::too_many_arguments)]
pub fn stroke_rounded_rect_alpha(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: f32,
    thickness: f32,
    rgb: (u8, u8, u8),
    alpha: u8,
) {
    if w <= 0 || h <= 0 || alpha == 0 || thickness <= 0.0 {
        return;
    }
    let bw = surface.width() as i32;
    let bh = surface.height() as i32;
    let x0 = x.max(0).min(bw);
    let y0 = y.max(0).min(bh);
    let x1 = (x + w).max(0).min(bw);
    let y1 = (y + h).max(0).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let r = radius.max(0.0).min((w.min(h) as f32) * 0.5);
    let stride = surface.width() as usize;
    let buf = surface.pixels_mut();
    let half_w = w as f32 * 0.5;
    let half_h = h as f32 * 0.5;
    let mid_x = x as f32 + half_w;
    let mid_y = y as f32 + half_h;
    let inner_x = (half_w - r).max(0.0);
    let inner_y = (half_h - r).max(0.0);
    let t = thickness.max(1.0);
    let skip_margin = (r + t + 2.0).ceil() as i32;

    for py in y0..y1 {
        let cy = py as f32 + 0.5;
        let row_off = (py as usize) * stride;
        let skip_inner = py >= y + skip_margin && py < y + h - skip_margin;
        for px in x0..x1 {
            if skip_inner && px >= x + skip_margin && px < x + w - skip_margin {
                continue;
            }
            let cx = px as f32 + 0.5;
            let qx = (cx - mid_x).abs() - inner_x;
            let qy = (cy - mid_y).abs() - inner_y;
            let outside = (qx.max(0.0).hypot(qy.max(0.0))) + qx.max(qy).min(0.0) - r;
            // Distance inside [ -t, 0 ]
            let outer_cov = (0.5 - outside).clamp(0.0, 1.0);
            let inner_cov = (0.5 - (outside + t)).clamp(0.0, 1.0);
            let cov = (outer_cov - inner_cov).max(0.0);
            if cov <= 0.0 {
                continue;
            }
            let eff_a = ((alpha as f32 * cov).round() as u32).min(255);
            if eff_a == 0 {
                continue;
            }
            let off = (row_off + px as usize) * 4;
            let inv = 255 - eff_a;
            buf[off] = ((rgb.2 as u32 * eff_a + buf[off] as u32 * inv + 127) / 255) as u8;
            buf[off + 1] =
                ((rgb.1 as u32 * eff_a + buf[off + 1] as u32 * inv + 127) / 255) as u8;
            buf[off + 2] =
                ((rgb.0 as u32 * eff_a + buf[off + 2] as u32 * inv + 127) / 255) as u8;
            buf[off + 3] = 255;
        }
    }
}

/// Fill an anti-aliased circle centered at `(cx, cy)` with radius `r`.
pub fn fill_circle_aa(
    surface: &mut ShmSurface,
    cx: f32,
    cy: f32,
    r: f32,
    rgb: (u8, u8, u8),
) {
    if r <= 0.0 {
        return;
    }
    let bw = surface.width() as i32;
    let bh = surface.height() as i32;
    let x0 = ((cx - r - 1.0).floor() as i32).max(0).min(bw);
    let y0 = ((cy - r - 1.0).floor() as i32).max(0).min(bh);
    let x1 = ((cx + r + 1.0).ceil() as i32).max(0).min(bw);
    let y1 = ((cy + r + 1.0).ceil() as i32).max(0).min(bh);
    let stride = surface.width() as usize;
    let buf = surface.pixels_mut();
    for py in y0..y1 {
        let dy = (py as f32 + 0.5) - cy;
        let row_off = (py as usize) * stride;
        for px in x0..x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dist = (dx * dx + dy * dy).sqrt() - r;
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }
            let a = (cov * 255.0).round() as u32;
            let off = (row_off + px as usize) * 4;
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
    }
}

/// Stroke an anti-aliased circle ring centered at `(cx, cy)` with radius `r` and stroke `width`.
pub fn stroke_circle_aa(
    surface: &mut ShmSurface,
    cx: f32,
    cy: f32,
    r: f32,
    width: f32,
    rgb: (u8, u8, u8),
) {
    if r <= 0.0 || width <= 0.0 {
        return;
    }
    let hw = width * 0.5;
    let outer = r + hw;
    let bw = surface.width() as i32;
    let bh = surface.height() as i32;
    let x0 = ((cx - outer - 1.0).floor() as i32).max(0).min(bw);
    let y0 = ((cy - outer - 1.0).floor() as i32).max(0).min(bh);
    let x1 = ((cx + outer + 1.0).ceil() as i32).max(0).min(bw);
    let y1 = ((cy + outer + 1.0).ceil() as i32).max(0).min(bh);
    let stride = surface.width() as usize;
    let buf = surface.pixels_mut();
    for py in y0..y1 {
        let dy = (py as f32 + 0.5) - cy;
        let row_off = (py as usize) * stride;
        for px in x0..x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dist = ((dx * dx + dy * dy).sqrt() - r).abs() - hw;
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }
            let a = (cov * 255.0).round() as u32;
            let off = (row_off + px as usize) * 4;
            let inv = 255 - a;
            buf[off] = ((rgb.2 as u32 * a + buf[off] as u32 * inv + 127) / 255) as u8;
            buf[off + 1] = ((rgb.1 as u32 * a + buf[off + 1] as u32 * inv + 127) / 255) as u8;
            buf[off + 2] = ((rgb.0 as u32 * a + buf[off + 2] as u32 * inv + 127) / 255) as u8;
            buf[off + 3] = 255;
        }
    }
}

/// Draw a smooth anti-aliased round-cap line segment directly onto an arbitrary BGRA32 buffer
/// (used for the Marker Editor stroke layer).
#[allow(clippy::too_many_arguments)]
pub fn draw_segment_bgra_aa(
    buf: &mut [u8],
    bw: u32,
    bh: u32,
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
    radius: f32,
    rgb: (u8, u8, u8),
) {
    let r = radius.max(0.5);
    let x0 = ((ax.min(bx) - r - 1.5).floor() as i32).clamp(0, bw as i32);
    let y0 = ((ay.min(by) - r - 1.5).floor() as i32).clamp(0, bh as i32);
    let x1 = ((ax.max(bx) + r + 1.5).ceil() as i32).clamp(0, bw as i32);
    let y1 = ((ay.max(by) + r + 1.5).ceil() as i32).clamp(0, bh as i32);
    let vx = bx - ax;
    let vy = by - ay;
    let len2 = vx * vx + vy * vy;
    let stride = bw as usize;

    for py in y0..y1 {
        let pfy = py as f32 + 0.5;
        let row_off = (py as usize) * stride;
        for px in x0..x1 {
            let pfx = px as f32 + 0.5;
            let dist = if len2 < 1e-6 {
                (pfx - ax).hypot(pfy - ay)
            } else {
                let t = (((pfx - ax) * vx + (pfy - ay) * vy) / len2).clamp(0.0, 1.0);
                (pfx - (ax + t * vx)).hypot(pfy - (ay + t * vy))
            };
            let cov = (0.5 - (dist - r)).clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }
            let a = (cov * 255.0).round() as u32;
            let off = (row_off + px as usize) * 4;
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
    }
}

/// Draw a dark translucent rounded pill (`rgba(0,0,0,180)`, `r = 4*scale`) with centered white text.
pub fn draw_pill(
    surface: &mut ShmSurface,
    text: &mut Option<TextEngine>,
    rect: PxRect,
    label: &str,
    scale: f32,
) {
    fill_rounded_rect_alpha(
        surface,
        rect.x,
        rect.y,
        rect.w,
        rect.h,
        4.0 * scale,
        (0, 0, 0),
        180,
    );
    if let Some(eng) = text.as_mut() {
        let tw = eng.measure_width(label, UI_FONT_PX, scale, FontRole::UiRegular);
        let (asc, _desc, lh) = eng.line_metrics(UI_FONT_PX, scale, FontRole::UiRegular);
        let tx = rect.x + ((rect.w - tw) / 2).max(2);
        let ty = rect.y + (rect.h - lh) / 2 + asc;
        surface.draw_text(
            eng,
            tx,
            ty,
            rect.right() - 2,
            label,
            UI_FONT_PX,
            scale,
            FontRole::UiRegular,
            (255, 255, 255),
        );
    }
}

/// Dim a sub-rectangle from `raw_bgra` into `surface`.
fn dim_rect_from_raw(
    surface: &mut ShmSurface,
    raw_bgra: &[u8],
    stride_w: u32,
    rect: PxRect,
) {
    let bw = surface.width() as i32;
    let bh = surface.height() as i32;
    let r = rect.clamp(bw, bh);
    if r.is_empty() {
        return;
    }
    let stride = stride_w as usize * 4;
    let dst = surface.pixels_mut();
    for py in r.y..r.bottom() {
        let row = (py as usize) * stride;
        let x0 = (r.x as usize) * 4;
        let x1 = (r.right() as usize) * 4;
        if row + x1 > raw_bgra.len() || row + x1 > dst.len() {
            continue;
        }
        let s_row = &raw_bgra[row + x0..row + x1];
        let d_row = &mut dst[row + x0..row + x1];
        crate::capture::dim_slice_swar(s_row, d_row);
    }
}

/// Copy an un-dimmed sub-rectangle from `raw_bgra` into `surface`.
fn copy_rect_from_raw(
    surface: &mut ShmSurface,
    raw_bgra: &[u8],
    stride_w: u32,
    rect: PxRect,
) {
    let bw = surface.width() as i32;
    let bh = surface.height() as i32;
    let r = rect.clamp(bw, bh);
    if r.is_empty() {
        return;
    }
    let stride = stride_w as usize * 4;
    let row_bytes = (r.w as usize) * 4;
    let dst = surface.pixels_mut();
    for py in r.y..r.bottom() {
        let off = (py as usize) * stride + (r.x as usize) * 4;
        if off + row_bytes <= raw_bgra.len() && off + row_bytes <= dst.len() {
            dst[off..off + row_bytes].copy_from_slice(&raw_bgra[off..off + row_bytes]);
        }
    }
}

/// Compute the pixel dimensions badge rect and text for a selection `sel`.
pub fn selection_badge(
    sel: PxRect,
    scr_w: i32,
    scale: f32,
    text: &mut Option<TextEngine>,
) -> (PxRect, String) {
    let txt = format!("{} × {}", sel.w, sel.h);
    let lh = text
        .as_mut()
        .map(|e| e.line_metrics(UI_FONT_PX, scale, FontRole::UiRegular).2)
        .unwrap_or_else(|| (16.0 * scale).round() as i32);
    let tw = text
        .as_mut()
        .map(|e| e.measure_width(&txt, UI_FONT_PX, scale, FontRole::UiRegular))
        .unwrap_or_else(|| (txt.len() as i32) * ((8.0 * scale).round() as i32));
    let pad = ((4.0 * scale).round() as i32).max(lh / 4);
    let bw = tw + 2 * pad;
    let bh = lh + pad;
    let mut bx = sel.x.max(0).min((scr_w - bw).max(0));
    let mut by = sel.y - bh - pad;
    if by < 0 {
        by = sel.y + pad;
        bx = (bx + pad).min((scr_w - bw).max(0));
    }
    (PxRect::new(bx, by, bw, bh), txt)
}

/// Full visual state passed to overlay rendering.
pub struct OverlayRenderState<'a> {
    pub raw_bgra: &'a [u8],
    pub scr_w: u32,
    pub scr_h: u32,
    pub scale: f32,
    pub mode: OverlayMode,
    pub started: bool,
    pub bar_on: bool,
    pub drag_btn: Option<DragButton>,
    pub sel: Option<PxRect>,
    pub win_hover: Option<PxRect>,
    pub cursor: (i32, i32),
    pub color_fmt_idx: u8,
}

/// Returned layout metadata (hit rects and current dirty bounds for fast incremental redraws).
#[derive(Debug, Default, Clone)]
pub struct OverlayRenderOut {
    pub hit_regions: Vec<(PxRect, HintAction)>,
    pub deco_bounds: PxRect,
}

/// Render ONLY the overlay decorations (selection, badge, top hints, or color picker)
/// when `surface` has ALREADY been populated with the dimmed (or un-dimmed) root pixels!
pub fn render_overlay_decorations_only(
    surface: &mut ShmSurface,
    text: &mut Option<TextEngine>,
    st: &OverlayRenderState<'_>,
) -> OverlayRenderOut {
    let mut out = OverlayRenderOut::default();
    if st.mode == OverlayMode::ColorPicker {
        out.deco_bounds = paint_color_picker(surface, text, st);
        return out;
    }
    out.deco_bounds = paint_selection_and_badge(surface, text, st);
    out.hit_regions = paint_top_hints(surface, text, st);
    out
}

/// Render the full overlay frame (used on mode switch and Expose).
pub fn render_overlay_full(
    surface: &mut ShmSurface,
    text: &mut Option<TextEngine>,
    st: &OverlayRenderState<'_>,
) -> OverlayRenderOut {
    let mut out = OverlayRenderOut::default();
    let full = PxRect::new(0, 0, st.scr_w as i32, st.scr_h as i32);

    if st.mode == OverlayMode::ColorPicker {
        copy_rect_from_raw(surface, st.raw_bgra, st.scr_w, full);
        out.deco_bounds = paint_color_picker(surface, text, st);
        return out;
    }

    dim_rect_from_raw(surface, st.raw_bgra, st.scr_w, full);
    out.deco_bounds = paint_selection_and_badge(surface, text, st);
    out.hit_regions = paint_top_hints(surface, text, st);
    out
}

/// Fast incremental drag redraw: touches ONLY `prev_deco ∪ new_deco` so 160 Hz 4K drag
/// stays `< 1 ms` per frame with zero flicker!
pub fn render_overlay_dirty(
    surface: &mut ShmSurface,
    text: &mut Option<TextEngine>,
    st: &OverlayRenderState<'_>,
    prev_deco: PxRect,
) -> OverlayRenderOut {
    let mut out = OverlayRenderOut::default();
    let sw = st.scr_w as i32;
    let sh = st.scr_h as i32;

    if st.mode == OverlayMode::ColorPicker {
        // Restore un-dimmed background behind previous loupe + top hint pill
        copy_rect_from_raw(surface, st.raw_bgra, st.scr_w, prev_deco);
        out.deco_bounds = paint_color_picker(surface, text, st);
        return out;
    }

    // Re-dim only the previous selection + badge area
    if !prev_deco.is_empty() {
        dim_rect_from_raw(surface, st.raw_bgra, st.scr_w, prev_deco.clamp(sw, sh));
    }
    out.deco_bounds = paint_selection_and_badge(surface, text, st);
    out.hit_regions = paint_top_hints(surface, text, st);
    out
}

fn paint_selection_and_badge(
    surface: &mut ShmSurface,
    text: &mut Option<TextEngine>,
    st: &OverlayRenderState<'_>,
) -> PxRect {
    let sw = st.scr_w as i32;
    let sh = st.scr_h as i32;
    let active_sel = st.sel.or_else(|| {
        if st.mode == OverlayMode::Window {
            st.win_hover
        } else {
            None
        }
    });
    let Some(sel) = active_sel else {
        return PxRect::default();
    };
    let sel = sel.clamp(sw, sh);
    if sel.is_empty() {
        return PxRect::default();
    }

    // Un-dim exact selection rectangle
    copy_rect_from_raw(surface, st.raw_bgra, st.scr_w, sel);

    let border_col = match st.mode {
        OverlayMode::TextOcr => COL_TEXT,
        _ if st.drag_btn == Some(DragButton::Right) => COL_EDIT,
        _ => COL_QUICK,
    };
    let is_win_hover = st.mode == OverlayMode::Window && st.sel.is_none();
    let thickness = if is_win_hover {
        (2.0 * st.scale).round().max(2.0) as i32
    } else {
        (1.0 * st.scale).round().max(1.0) as i32
    };
    let bx = (sel.x - thickness / 2).max(0);
    let by = (sel.y - thickness / 2).max(0);
    let bw = (sel.w + thickness).min(sw - bx);
    let bh = (sel.h + thickness).min(sh - by);
    surface.stroke_rect(bx, by, bw, bh, thickness, border_col);

    let mut bounds = PxRect::new(bx, by, bw, bh).expand(thickness + 2);
    if st.sel.is_some() {
        let (badge_rc, badge_txt) = selection_badge(sel, sw, st.scale, text);
        draw_pill(surface, text, badge_rc, &badge_txt, st.scale);
        bounds = bounds.union(badge_rc.expand(2));
    }
    bounds.clamp(sw, sh)
}

fn paint_top_hints(
    surface: &mut ShmSurface,
    text: &mut Option<TextEngine>,
    st: &OverlayRenderState<'_>,
) -> Vec<(PxRect, HintAction)> {
    let mut hits = Vec::new();
    let sw = st.scr_w as i32;
    let lh = text
        .as_mut()
        .map(|e| e.line_metrics(UI_FONT_PX, st.scale, FontRole::UiRegular).2)
        .unwrap_or_else(|| (16.0 * st.scale).round() as i32);
    let pad = (lh / 2).max(6);
    let ph = lh + 2 * pad;
    let y0 = 3 * pad;

    let measure = |eng_opt: &mut Option<TextEngine>, s: &str| -> i32 {
        eng_opt
            .as_mut()
            .map(|e| e.measure_width(s, UI_FONT_PX, st.scale, FontRole::UiRegular))
            .unwrap_or_else(|| (s.len() as i32) * ((8.0 * st.scale).round() as i32))
    };

    match st.mode {
        OverlayMode::Window => {
            let txt = i18n::tr(
                "Window: click to snip it, right-click to draw on it     W: back     Esc: cancel",
            );
            let w = measure(text, txt) + 4 * pad;
            let x0 = (sw - w) / 2;
            draw_pill(surface, text, PxRect::new(x0, y0, w, ph), txt, st.scale);
        }
        OverlayMode::TextOcr => {
            let txt = i18n::tr("Text: drag over the text to copy it     T: back     Esc: cancel");
            let w = measure(text, txt) + 4 * pad;
            let x0 = (sw - w) / 2;
            draw_pill(surface, text, PxRect::new(x0, y0, w, ph), txt, st.scale);
        }
        OverlayMode::Region if !st.started => {
            let bar_on_tag = i18n::tr(" [Bar: ON]");
            let bar_tag = if st.bar_on { bar_on_tag } else { "" };
            let bar_item = if i18n::current_locale() == "en" {
                format!("B: bar{bar_tag}")
            } else {
                let bar_word = bar_on_tag
                    .trim()
                    .trim_start_matches('[')
                    .split(':')
                    .next()
                    .unwrap_or("bar")
                    .trim();
                format!("B: {bar_word}{bar_tag}")
            };
            let segs: Vec<(String, Option<HintAction>)> = vec![
                (i18n::tr("Drag: snip").into(), None),
                (i18n::tr("Middle-click: full screen").into(), Some(HintAction::Fullscreen)),
                (i18n::tr("Right-drag: draw on it").into(), None),
                (i18n::tr("W: window").into(), Some(HintAction::WindowMode)),
                (i18n::tr("T: text").into(), Some(HintAction::TextMode)),
                (bar_item, Some(HintAction::ToggleBar)),
                (i18n::tr("3 / 5 / 9: delay").into(), Some(HintAction::Delay3)),
                (i18n::tr("Esc: cancel").into(), Some(HintAction::Cancel)),
            ];
            let sep = "     ";
            let full_txt: String = segs
                .iter()
                .map(|(s, _)| s.as_str())
                .collect::<Vec<_>>()
                .join(sep);
            let btn_txt = i18n::tr("Pick color (C)");
            let w = measure(text, &full_txt) + 4 * pad;
            let bw = measure(text, btn_txt) + 3 * pad;
            let gap = pad;
            let total_w = w + gap + bw;
            let x0 = (sw - total_w) / 2;

            let main_rc = PxRect::new(x0, y0, w, ph);
            draw_pill(surface, text, main_rc, &full_txt, st.scale);

            let btn_rc = PxRect::new(x0 + w + gap, y0, bw, ph);
            draw_pill(surface, text, btn_rc, btn_txt, st.scale);
            hits.push((btn_rc, HintAction::PickColor));

            // Compute exact clickable hit-rects for segments inside the main pill
            let mut cursor_x = x0 + 2 * pad;
            let sep_w = measure(text, sep);
            for (seg_str, act) in &segs {
                let seg_w = measure(text, seg_str);
                if let Some(a) = *act {
                    hits.push((PxRect::new(cursor_x - pad / 2, y0, seg_w + pad, ph), a));
                }
                cursor_x += seg_w + sep_w;
            }
        }
        _ => {}
    }

    hits
}

/// Sample `(r, g, b)` at physical pixel `(px, py)` from `raw_bgra`.
pub fn sample_rgb(raw_bgra: &[u8], scr_w: u32, scr_h: u32, px: i32, py: i32) -> (u8, u8, u8) {
    let cx = px.clamp(0, (scr_w as i32) - 1) as usize;
    let cy = py.clamp(0, (scr_h as i32) - 1) as usize;
    let off = (cy * (scr_w as usize) + cx) * 4;
    if off + 3 < raw_bgra.len() {
        (raw_bgra[off + 2], raw_bgra[off + 1], raw_bgra[off])
    } else {
        (0, 0, 0)
    }
}

/// Paint the exact 11×11 zoomed color picker loupe + top hint pill (matching Python `03_color_picker.png` 1:1).
fn paint_color_picker(
    surface: &mut ShmSurface,
    text: &mut Option<TextEngine>,
    st: &OverlayRenderState<'_>,
) -> PxRect {
    let sw = st.scr_w as i32;
    let sh = st.scr_h as i32;
    let sc = st.scale;
    let (px, py) = (st.cursor.0.clamp(0, sw - 1), st.cursor.1.clamp(0, sh - 1));
    let (r, g, b) = sample_rgb(st.raw_bgra, st.scr_w, st.scr_h, px, py);
    let txt = format_color(r, g, b, st.color_fmt_idx);

    let lh = text
        .as_mut()
        .map(|e| e.line_metrics(UI_FONT_PX, sc, FontRole::UiRegular).2)
        .unwrap_or_else(|| (16.0 * sc).round() as i32);
    let pad = (lh / 2).max(6);
    let hint = if i18n::current_locale() == "en" {
        format!("Color picker: click to copy   Right-click: format ({txt})   C: back   Esc: cancel")
    } else {
        format!(
            "{}: {}   {}: {} ({txt})   C: {}   {}",
            i18n::tr("Color"),
            i18n::tr("Click to copy"),
            i18n::tr("Right-click"),
            i18n::tr("Format"),
            i18n::tr("Back"),
            i18n::tr("Esc: cancel"),
        )
    };
    let hw = text
        .as_mut()
        .map(|e| e.measure_width(&hint, UI_FONT_PX, sc, FontRole::UiRegular))
        .unwrap_or_else(|| (hint.len() as i32) * ((8.0 * sc).round() as i32))
        + 4 * pad;
    let hh = lh + 2 * pad;
    let hint_rc = PxRect::new((sw - hw) / 2, 3 * pad, hw, hh);
    draw_pill(surface, text, hint_rc, &hint, sc);

    // Zoomed 11x11 pixel loupe (10 logical px per source pixel)
    let cells = 11i32;
    let cell_px = (10.0 * sc).round().max(4.0) as i32;
    let zoom_sz = cells * cell_px;
    let foot_h = ((28.0 * sc).round() as i32).max(lh + (10.0 * sc).round() as i32);
    let txt_w = text
        .as_mut()
        .map(|e| e.measure_width(&txt, UI_FONT_PX, sc, FontRole::UiRegular))
        .unwrap_or_else(|| (txt.len() as i32) * ((8.0 * sc).round() as i32));
    let card_w = (zoom_sz + (8.0 * sc).round() as i32).max(txt_w + (42.0 * sc).round() as i32);
    let card_h = zoom_sz + foot_h + (10.0 * sc).round() as i32;

    let off20 = (20.0 * sc).round() as i32;
    let margin8 = (8.0 * sc).round() as i32;
    let mut lx = px + off20;
    let mut ly = py + off20;
    if lx + card_w > sw - margin8 {
        lx = px - card_w - off20;
    }
    if ly + card_h > sh - margin8 {
        ly = py - card_h - off20;
    }
    lx = lx.clamp(margin8, (sw - card_w - margin8).max(margin8));
    ly = ly.clamp(margin8, (sh - card_h - margin8).max(margin8));

    fill_rounded_rect_alpha(surface, lx, ly, card_w, card_h, 6.0 * sc, (24, 24, 24), 235);
    stroke_rounded_rect_alpha(
        surface,
        lx,
        ly,
        card_w,
        card_h,
        6.0 * sc,
        sc.max(1.0),
        (220, 220, 220),
        200,
    );

    let zx = lx + (card_w - zoom_sz) / 2;
    let zy = ly + (4.0 * sc).round() as i32;
    let half = cells / 2;
    for dy in -half..=half {
        for dx in -half..=half {
            let rgb = sample_rgb(st.raw_bgra, st.scr_w, st.scr_h, px + dx, py + dy);
            surface.fill_rect(
                zx + (dx + half) * cell_px,
                zy + (dy + half) * cell_px,
                cell_px,
                cell_px,
                rgb,
            );
        }
    }

    // Center pixel highlight crosshair
    let cx = zx + half * cell_px;
    let cy = zy + half * cell_px;
    let lum = 0.299 * f32::from(r) + 0.587 * f32::from(g) + 0.114 * f32::from(b);
    let cross_col = if lum > 140.0 {
        (0, 0, 0)
    } else {
        (255, 255, 255)
    };
    let b1 = sc.round().max(1.0) as i32;
    surface.stroke_rect(cx, cy, cell_px, cell_px, b1, cross_col);
    surface.stroke_rect(zx, zy, zoom_sz, zoom_sz, b1, (90, 90, 90));

    // Footer: swatch + formatted color value
    let fy = zy + zoom_sz + (6.0 * sc).round() as i32;
    let sw_sz = (16.0 * sc).round() as i32;
    let sw_x = lx + (8.0 * sc).round() as i32;
    let sw_y = fy + (foot_h - (4.0 * sc).round() as i32 - sw_sz) / 2;
    surface.fill_rect(sw_x, sw_y, sw_sz, sw_sz, (r, g, b));
    surface.stroke_rect(sw_x, sw_y, sw_sz, sw_sz, b1, (200, 200, 200));

    if let Some(eng) = text.as_mut() {
        let (asc, _d, lh_f) = eng.line_metrics(UI_FONT_PX, sc, FontRole::UiRegular);
        let tx = lx + (30.0 * sc).round() as i32;
        let ty = fy + (foot_h - (4.0 * sc).round() as i32 - lh_f) / 2 + asc;
        surface.draw_text(
            eng,
            tx,
            ty,
            lx + card_w - (6.0 * sc).round() as i32,
            &txt,
            UI_FONT_PX,
            sc,
            FontRole::UiRegular,
            (255, 255, 255),
        );
    }

    let card_rc = PxRect::new(lx, ly, card_w, card_h).expand(4);
    hint_rc.expand(4).union(card_rc).clamp(sw, sh)
}

fn countdown_label(secs: u64) -> String {
    if i18n::current_locale() == "en" {
        format!("Snip in {secs} s")
    } else {
        format!("{}: {secs} s", i18n::tr("Snip"))
    }
}

/// Compute exact countdown box dimensions matching Python `05_countdown.png` (`5*lh × 2*lh`),
/// expanding cleanly when a translated countdown label is wider.
pub fn countdown_dims(text: &mut Option<TextEngine>, scale: f32) -> (u32, u32, i32) {
    let lh = text
        .as_mut()
        .map(|e| e.line_metrics(UI_FONT_PX, scale, FontRole::UiRegular).2)
        .unwrap_or_else(|| (16.0 * scale).round() as i32)
        .max(16);
    let sample = countdown_label(9);
    let tw = text
        .as_mut()
        .map(|e| e.measure_width(&sample, UI_FONT_PX, scale, FontRole::UiRegular))
        .unwrap_or(0);
    let pad = (lh / 2).max(6);
    (((lh * 5).max(tw + 2 * pad)) as u32, (lh * 2) as u32, lh)
}

/// Render the top-right countdown pill matching Python `05_countdown.png` 1:1.
pub fn render_countdown(
    surface: &mut ShmSurface,
    text: &mut Option<TextEngine>,
    secs: u64,
    scale: f32,
) {
    let w = surface.width() as i32;
    let h = surface.height() as i32;
    let b1 = scale.round().max(1.0) as i32;
    surface.clear((32, 32, 32));
    surface.stroke_rect(0, 0, w, h, b1, COL_QUICK);
    if let Some(eng) = text.as_mut() {
        let label = countdown_label(secs);
        let tw = eng.measure_width(&label, UI_FONT_PX, scale, FontRole::UiRegular);
        let (asc, _d, lh) = eng.line_metrics(UI_FONT_PX, scale, FontRole::UiRegular);
        surface.draw_text(
            eng,
            ((w - tw) / 2).max(2),
            (h - lh) / 2 + asc,
            w - 2,
            &label,
            UI_FONT_PX,
            scale,
            FontRole::UiRegular,
            (255, 255, 255),
        );
    }
}

/// Compute toast dimensions matching Python `Toast` (`tw + 4*pad × lh + 2*pad`).
pub fn toast_dims(text: &mut Option<TextEngine>, msg: &str, scale: f32) -> (u32, u32) {
    let lh = text
        .as_mut()
        .map(|e| e.line_metrics(UI_FONT_PX, scale, FontRole::UiRegular).2)
        .unwrap_or_else(|| (16.0 * scale).round() as i32)
        .max(16);
    let tw = text
        .as_mut()
        .map(|e| e.measure_width(msg, UI_FONT_PX, scale, FontRole::UiRegular))
        .unwrap_or_else(|| (msg.len() as i32) * ((8.0 * scale).round() as i32));
    let pad = (lh / 2).max(6);
    ((tw + 4 * pad).max(80) as u32, (lh + 2 * pad).max(28) as u32)
}

/// Render a dark frameless toast notification matching Python `Toast` 1:1.
pub fn render_toast(
    surface: &mut ShmSurface,
    text: &mut Option<TextEngine>,
    msg: &str,
    scale: f32,
) {
    let w = surface.width() as i32;
    let h = surface.height() as i32;
    let b1 = scale.round().max(1.0) as i32;
    surface.clear((32, 32, 32));
    surface.stroke_rect(0, 0, w, h, b1, (90, 90, 90));
    if let Some(eng) = text.as_mut() {
        let tw = eng.measure_width(msg, UI_FONT_PX, scale, FontRole::UiRegular);
        let (asc, _d, lh) = eng.line_metrics(UI_FONT_PX, scale, FontRole::UiRegular);
        surface.draw_text(
            eng,
            ((w - tw) / 2).max(2),
            (h - lh) / 2 + asc,
            w - 2,
            msg,
            UI_FONT_PX,
            scale,
            FontRole::UiRegular,
            (255, 255, 255),
        );
    }
}
