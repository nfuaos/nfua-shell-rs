//! Palette and drawing primitives in logical pixels on the shared `ShmSurface` / `TextEngine`
//! stack. Every coordinate here is logical (920 × 640 window); `px()` maps to device pixels so
//! edges land on whole pixels at 100 %, 125 %, 150 % and 200 %.

use nfua_common_rs::modern_ui::{fill_rounded_rect, fill_rounded_rect_alpha, stroke_rounded_rect};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

pub type Rgb = (u8, u8, u8);

pub const fn hex(v: u32) -> Rgb {
    ((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

/// Partition colours of the disk bar.
pub const PART_ESP: Rgb = hex(0xf59e0b);
pub const PART_LINUX: Rgb = hex(0x38bdf8);
pub const PART_OTHER: Rgb = hex(0x10b981);
pub const PART_FREE: Rgb = hex(0x2a2f3a);
/// Left segment of the dual-boot split slider (Existing OS in slate-indigo).
pub const SPLIT_EXISTING: Rgb = hex(0x4b5582);

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub light: bool,
    pub bg: Rgb,
    pub sidebar: Rgb,
    pub card: Rgb,
    pub card_hover: Rgb,
    pub input: Rgb,
    pub border: Rgb,
    pub border_strong: Rgb,
    pub text: Rgb,
    pub dim: Rgb,
    pub faint: Rgb,
    /// Button / selection fill.
    pub accent: Rgb,
    /// Accent for text and thin marks on the background.
    pub accent_fg: Rgb,
    pub on_accent: Rgb,
    pub danger: Rgb,
    pub danger_bg: Rgb,
    pub danger_border: Rgb,
    pub success: Rgb,
    pub warn: Rgb,
    pub warn_bg: Rgb,
    pub free: Rgb,
}

impl Palette {
    pub fn new(light: bool) -> Self {
        if light {
            Palette {
                light,
                bg: hex(0xf4f6f9),
                sidebar: hex(0xe8ecf2),
                card: hex(0xffffff),
                card_hover: hex(0xf0f5fc),
                input: hex(0xffffff),
                border: hex(0xd6dce5),
                border_strong: hex(0xa9b3c1),
                text: hex(0x161b24),
                dim: hex(0x566072),
                faint: hex(0x8a93a3),
                accent: hex(0x0078d7),
                accent_fg: hex(0x0067b8),
                on_accent: hex(0xffffff),
                danger: hex(0xc9252d),
                danger_bg: hex(0xfdecec),
                danger_border: hex(0xf2a7aa),
                success: hex(0x168a4a),
                warn: hex(0xb45309),
                warn_bg: hex(0xfff4e0),
                free: hex(0xdfe4eb),
            }
        } else {
            Palette {
                light,
                bg: hex(0x15181e),
                sidebar: hex(0x0f1115),
                card: hex(0x1d2129),
                card_hover: hex(0x242a35),
                input: hex(0x111419),
                border: hex(0x2d333f),
                border_strong: hex(0x4a5262),
                text: hex(0xeceff4),
                dim: hex(0xa3abb8),
                faint: hex(0x6d7584),
                accent: hex(0x0078d7),
                accent_fg: hex(0x4cb0ff),
                on_accent: hex(0xffffff),
                danger: hex(0xff5c63),
                danger_bg: hex(0x3a1a1e),
                danger_border: hex(0x7a2e35),
                success: hex(0x3ccf7e),
                warn: hex(0xf5a524),
                warn_bg: hex(0x3a2a10),
                free: PART_FREE,
            }
        }
    }
}

/// Mix `a` towards `b` by `t` (0..=1).
pub fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t.clamp(0.0, 1.0)).round() as u8;
    (m(a.0, b.0), m(a.1, b.1), m(a.2, b.2))
}

/// A rectangle in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Rect { x, y, w, h }
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x as f32 && y >= self.y as f32 && x < (self.x + self.w) as f32 && y < (self.y + self.h) as f32
    }
}

/// The drawing context of one frame.
pub struct Painter<'a> {
    pub surf: &'a mut ShmSurface,
    pub text: &'a mut TextEngine,
    pub s: f32,
    pub pal: Palette,
    /// Modern shell style: rounder corners.
    pub modern: bool,
    /// Pointer position (logical), for hover.
    pub pointer: Option<(f32, f32)>,
    /// Pointer position where primary mouse button was pressed (logical), for pressed highlight.
    pub pressed: Option<(f32, f32)>,
    /// Clip of the drawing (logical): `None` = whole window.
    pub clip_y: Option<(i32, i32)>,
}

impl<'a> Painter<'a> {
    pub fn px(&self, v: i32) -> i32 {
        (v as f32 * self.s).round() as i32
    }

    pub fn pxf(&self, v: f32) -> f32 {
        v * self.s
    }

    /// Corner radius for the style: classic 4, modern `r`.
    pub fn r(&self, modern_r: i32) -> i32 {
        if self.modern {
            modern_r
        } else {
            modern_r.min(4)
        }
    }

    fn phys(&self, x: i32, y: i32, w: i32, h: i32) -> (i32, i32, i32, i32) {
        let (x0, y0, x1, y1) = (self.px(x), self.px(y), self.px(x + w), self.px(y + h));
        (x0, y0, (x1 - x0).max(0), (y1 - y0).max(0))
    }

    pub fn hovered(&self, r: Rect) -> bool {
        self.pointer.is_some_and(|(x, y)| r.contains(x, y))
    }

    pub fn is_pressed(&self, r: Rect) -> bool {
        self.pressed.is_some_and(|(x, y)| r.contains(x, y)) && self.hovered(r)
    }

    pub fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgb) {
        let (x, y, w, h) = self.phys(x, y, w, h);
        self.surf.fill_rect(x, y, w, h, c);
    }

    pub fn blend(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgb, alpha: f32) {
        let (x, y, w, h) = self.phys(x, y, w, h);
        self.surf.blend_rect(x, y, w, h, c, (alpha.clamp(0.0, 1.0) * 255.0).round() as u8);
    }

    pub fn rfill(&mut self, r: Rect, radius: i32, c: Rgb) {
        let (x, y, w, h) = self.phys(r.x, r.y, r.w, r.h);
        let rad = self.px(radius).min(w / 2).min(h / 2);
        if rad <= 0 {
            self.surf.fill_rect(x, y, w, h, c);
        } else {
            fill_rounded_rect(self.surf, x, y, w, h, rad, c);
        }
    }

    pub fn rfill_alpha(&mut self, r: Rect, radius: i32, c: Rgb, alpha: f32) {
        let (x, y, w, h) = self.phys(r.x, r.y, r.w, r.h);
        let rad = self.px(radius).min(w / 2).min(h / 2);
        fill_rounded_rect_alpha(self.surf, x, y, w, h, rad.max(0), c, alpha);
    }

    /// Outline, `t` logical pixels thick (at least one device pixel).
    pub fn rstroke(&mut self, r: Rect, radius: i32, t: f32, c: Rgb) {
        let (x, y, w, h) = self.phys(r.x, r.y, r.w, r.h);
        let th = (t * self.s).round().max(1.0) as i32;
        let rad = self.px(radius).min(w / 2).min(h / 2);
        if rad <= 0 {
            self.surf.stroke_rect(x, y, w, h, th, c);
        } else {
            stroke_rounded_rect(self.surf, x, y, w, h, rad, th, c);
        }
    }

    /// A card: fill + 1 px border.
    pub fn card(&mut self, r: Rect, fill: Rgb, border: Rgb) {
        let rad = self.r(10);
        self.rfill(r, rad, border);
        let t = 1.0 / self.s;
        let inner = Rect::new(r.x, r.y, r.w, r.h);
        let (x, y, w, h) = self.phys(inner.x, inner.y, inner.w, inner.h);
        let b = (t * self.s).round().max(1.0) as i32;
        let rad_px = (self.px(rad) - b).max(0).min((w - 2 * b) / 2).min((h - 2 * b) / 2);
        if rad_px <= 0 {
            self.surf.fill_rect(x + b, y + b, w - 2 * b, h - 2 * b, fill);
        } else {
            fill_rounded_rect(self.surf, x + b, y + b, w - 2 * b, h - 2 * b, rad_px, fill);
        }
    }

    pub fn circle(&mut self, cx: f32, cy: f32, r: f32, c: Rgb) {
        let (x, y, d) = ((cx - r) * self.s, (cy - r) * self.s, 2.0 * r * self.s);
        let (xi, yi, di) = (x.round() as i32, y.round() as i32, d.round() as i32);
        fill_rounded_rect(self.surf, xi, yi, di, di, di / 2, c);
    }

    pub fn ring(&mut self, cx: f32, cy: f32, r: f32, t: f32, c: Rgb) {
        let (x, y, d) = ((cx - r) * self.s, (cy - r) * self.s, 2.0 * r * self.s);
        let (xi, yi, di) = (x.round() as i32, y.round() as i32, d.round() as i32);
        stroke_rounded_rect(self.surf, xi, yi, di, di, di / 2, (t * self.s).round().max(1.0) as i32, c);
    }

    /// Anti-aliased line (capsule) in logical coordinates.
    pub fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, c: Rgb) {
        let s = self.s;
        let (ax, ay, bx, by) = (x0 * s, y0 * s, x1 * s, y1 * s);
        let hw = (width * s / 2.0).max(0.6);
        let (bw, bh) = (self.surf.width() as i32, self.surf.height() as i32);
        let minx = ((ax.min(bx) - hw - 1.0).floor() as i32).max(0);
        let maxx = ((ax.max(bx) + hw + 1.0).ceil() as i32).min(bw - 1);
        let miny = ((ay.min(by) - hw - 1.0).floor() as i32).max(0).max(self.clip_y.map_or(0, |c| self.px(c.0)));
        let maxy = ((ay.max(by) + hw + 1.0).ceil() as i32).min(bh - 1).min(self.clip_y.map_or(i32::MAX, |c| self.px(c.1) - 1));
        let (dx, dy) = (bx - ax, by - ay);
        let len2 = (dx * dx + dy * dy).max(1e-6);
        let stride = bw as usize;
        let buf = self.surf.pixels_mut();
        for py in miny..=maxy {
            for px in minx..=maxx {
                let (fx, fy) = (px as f32 + 0.5, py as f32 + 0.5);
                let t = (((fx - ax) * dx + (fy - ay) * dy) / len2).clamp(0.0, 1.0);
                let (qx, qy) = (ax + t * dx - fx, ay + t * dy - fy);
                let d = (qx * qx + qy * qy).sqrt();
                let cov = (hw - d + 0.5).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }
                let o = (py as usize * stride + px as usize) * 4;
                if o + 3 >= buf.len() {
                    continue;
                }
                let bl = |dst: u8, src: u8| (dst as f32 + (src as f32 - dst as f32) * cov).round() as u8;
                buf[o] = bl(buf[o], c.2);
                buf[o + 1] = bl(buf[o + 1], c.1);
                buf[o + 2] = bl(buf[o + 2], c.0);
            }
        }
    }

    /// A check mark inside the square `(x, y, size)`.
    pub fn check(&mut self, x: f32, y: f32, size: f32, width: f32, c: Rgb) {
        let p = |fx: f32, fy: f32| (x + fx * size, y + fy * size);
        let (a, b, d) = (p(0.18, 0.52), p(0.42, 0.75), p(0.82, 0.28));
        self.line(a.0, a.1, b.0, b.1, width, c);
        self.line(b.0, b.1, d.0, d.1, width, c);
    }

    /// An X mark inside the square `(x, y, size)`.
    pub fn cross(&mut self, x: f32, y: f32, size: f32, width: f32, c: Rgb) {
        self.line(x + size * 0.25, y + size * 0.25, x + size * 0.75, y + size * 0.75, width, c);
        self.line(x + size * 0.75, y + size * 0.25, x + size * 0.25, y + size * 0.75, width, c);
    }

    /// A down chevron centred at `(cx, cy)`.
    pub fn chevron_down(&mut self, cx: f32, cy: f32, size: f32, c: Rgb) {
        self.line(cx - size, cy - size * 0.5, cx, cy + size * 0.5, 1.6, c);
        self.line(cx, cy + size * 0.5, cx + size, cy - size * 0.5, 1.6, c);
    }

    /// A small padlock in the square `(x, y, size)`.
    pub fn lock(&mut self, x: f32, y: f32, size: f32, c: Rgb) {
        let bw = size * 0.72;
        let bx = x + (size - bw) / 2.0;
        let by = y + size * 0.45;
        let r = Rect::new(bx.round() as i32, by.round() as i32, bw.round() as i32, (size * 0.5).round() as i32);
        self.rfill(r, 1, c);
        let sx = x + size * 0.3;
        let ex = x + size * 0.7;
        self.line(sx, by, sx, y + size * 0.25, size * 0.12, c);
        self.line(ex, by, ex, y + size * 0.25, size * 0.12, c);
        self.line(sx, y + size * 0.22, (sx + ex) / 2.0, y + size * 0.08, size * 0.12, c);
        self.line((sx + ex) / 2.0, y + size * 0.08, ex, y + size * 0.22, size * 0.12, c);
    }

    /// An eye (show password); `slash` crosses it out.
    pub fn eye(&mut self, cx: f32, cy: f32, size: f32, slash: bool, c: Rgb) {
        let w = size;
        let h = size * 0.55;
        let steps = 10;
        for side in [-1.0f32, 1.0] {
            let mut prev = (cx - w / 2.0, cy);
            for i in 1..=steps {
                let t = i as f32 / steps as f32;
                let xx = cx - w / 2.0 + w * t;
                let yy = cy + side * (h / 2.0) * (std::f32::consts::PI * t).sin();
                self.line(prev.0, prev.1, xx, yy, 1.4, c);
                prev = (xx, yy);
            }
        }
        self.circle(cx, cy, size * 0.16, c);
        if slash {
            self.line(cx - w * 0.42, cy + h * 0.75, cx + w * 0.42, cy - h * 0.75, 1.5, c);
        }
    }

    /// The NFUA 3×3 emblem: strict 90° corners, 8 `#38bdf8` tiles + `#ffd700` centre.
    pub fn emblem(&mut self, x: i32, y: i32, size: i32) {
        let (px, py, ps) = (self.px(x), self.px(y), self.px(size));
        self.surf.draw_nfua_logo_3x3(px, py, ps);
    }

    fn role(bold: bool) -> FontRole {
        if bold {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        }
    }

    /// Width of `t` in logical pixels.
    pub fn text_w(&mut self, t: &str, size: f32, bold: bool) -> f32 {
        self.text.measure_width(t, size, self.s, Self::role(bold)) as f32 / self.s
    }

    pub fn mono_w(&mut self, t: &str, size: f32) -> f32 {
        self.text.measure_width(t, size, self.s, FontRole::Mono) as f32 / self.s
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(&mut self, x: f32, cy: f32, t: &str, size: f32, role: FontRole, c: Rgb, max_w: f32) -> f32 {
        if t.is_empty() {
            return 0.0;
        }
        if let Some((y0, y1)) = self.clip_y {
            if cy < y0 as f32 || cy > y1 as f32 {
                return 0.0;
            }
        }
        let (asc, desc, _) = self.text.line_metrics(size, self.s, role);
        let base = (cy * self.s).round() as i32 + (asc - desc) / 2;
        let ox = (x * self.s).round() as i32;
        let maxp = ((max_w * self.s).round() as i32).max(1);
        let s = self.text.elide_right(t, maxp, size, self.s, role);
        let clip = ox + maxp + 1;
        let w = self.surf.draw_text(self.text, ox, base, clip, &s, size, self.s, role, c);
        w as f32 / self.s
    }

    /// Text vertically centred on `cy`, elided to `max_w`. Returns the drawn width.
    #[allow(clippy::too_many_arguments)]
    pub fn text(&mut self, x: f32, cy: f32, t: &str, size: f32, bold: bool, c: Rgb, max_w: f32) -> f32 {
        self.draw(x, cy, t, size, Self::role(bold), c, max_w)
    }

    /// Text vertically centred on `cy`, hard-clipped to `max_w` without adding an ellipsis (for
    /// active text inputs so caret & mouse coordinates map 1:1 to rendered glyph widths).
    #[allow(clippy::too_many_arguments)]
    pub fn text_clipped(&mut self, x: f32, cy: f32, t: &str, size: f32, bold: bool, c: Rgb, max_w: f32) -> f32 {
        if t.is_empty() {
            return 0.0;
        }
        if let Some((y0, y1)) = self.clip_y {
            if cy < y0 as f32 || cy > y1 as f32 {
                return 0.0;
            }
        }
        let role = Self::role(bold);
        let (asc, desc, _) = self.text.line_metrics(size, self.s, role);
        let base = (cy * self.s).round() as i32 + (asc - desc) / 2;
        let ox = (x * self.s).round() as i32;
        let maxp = ((max_w * self.s).round() as i32).max(1);
        let clip = ox + maxp + 1;
        let w = self.surf.draw_text(self.text, ox, base, clip, t, size, self.s, role, c);
        w as f32 / self.s
    }

    pub fn mono(&mut self, x: f32, cy: f32, t: &str, size: f32, c: Rgb, max_w: f32) -> f32 {
        self.draw(x, cy, t, size, FontRole::Mono, c, max_w)
    }

    /// Text centred in `r` with inner horizontal padding so long labels never touch borders.
    pub fn text_center(&mut self, r: Rect, t: &str, size: f32, bold: bool, c: Rgb) {
        let pad = 8.0_f32.min((r.w as f32 * 0.15).max(0.0));
        self.text_center_pad(r, t, size, bold, c, pad);
    }

    /// Text centred in `r` with explicit horizontal padding `pad` (e.g. `4.0` for compact pills/badges).
    pub fn text_center_pad(&mut self, r: Rect, t: &str, size: f32, bold: bool, c: Rgb, pad: f32) {
        let p = pad.max(0.0).min((r.w as f32 * 0.4).max(0.0));
        let avail = (r.w as f32 - p * 2.0).max(1.0);
        let w = self.text_w(t, size, bold).min(avail);
        self.text(
            r.x as f32 + p + (avail - w) / 2.0,
            r.y as f32 + r.h as f32 / 2.0,
            t,
            size,
            bold,
            c,
            avail,
        );
    }

    /// Right-aligned text ending at `right`.
    pub fn text_right(&mut self, right: f32, cy: f32, t: &str, size: f32, bold: bool, c: Rgb) -> f32 {
        let w = self.text_w(t, size, bold);
        self.text(right - w, cy, t, size, bold, c, w + 2.0);
        w
    }

    /// Right-aligned text ending at `right`, bounded to `max_w` so it never collides to the left.
    #[allow(clippy::too_many_arguments)]
    pub fn text_right_max(&mut self, right: f32, cy: f32, t: &str, size: f32, bold: bool, c: Rgb, max_w: f32) -> f32 {
        let cap = max_w.max(1.0);
        let w = self.text_w(t, size, bold).min(cap);
        self.text(right - w, cy, t, size, bold, c, cap);
        w
    }

    fn role_w(&mut self, t: &str, size: f32, role: FontRole) -> f32 {
        self.text.measure_width(t, size, self.s, role) as f32 / self.s
    }

    /// Push a single unspaced token that exceeds `max_w`, breaking cleanly at UTF-8 char boundaries
    /// so long paths (`/tmp/...`), UUIDs, and CJK/Thai text never truncate.
    fn push_long_token(&mut self, token: &str, size: f32, role: FontRole, max_w: f32, lines: &mut Vec<String>, cur: &mut String) {
        for ch in token.chars() {
            let prev_len = cur.len();
            cur.push(ch);
            if prev_len > 0 && self.role_w(cur, size, role) > max_w {
                cur.truncate(prev_len);
                lines.push(std::mem::take(cur));
                cur.push(ch);
            }
        }
    }

    fn wrap_role(&mut self, t: &str, size: f32, role: FontRole, max_w: f32) -> Vec<String> {
        let max_w = max_w.max(1.0);
        if !t.contains('\n') && self.role_w(t, size, role) <= max_w {
            return vec![t.to_string()];
        }
        let mut lines = Vec::new();
        for para in t.split('\n') {
            let mut cur = String::new();
            for word in para.split(' ') {
                if cur.is_empty() {
                    if self.role_w(word, size, role) <= max_w {
                        cur.push_str(word);
                    } else {
                        self.push_long_token(word, size, role, max_w, &mut lines, &mut cur);
                    }
                } else {
                    let cand = format!("{cur} {word}");
                    if self.role_w(&cand, size, role) <= max_w {
                        cur = cand;
                    } else {
                        lines.push(std::mem::take(&mut cur));
                        if self.role_w(word, size, role) <= max_w {
                            cur.push_str(word);
                        } else {
                            self.push_long_token(word, size, role, max_w, &mut lines, &mut cur);
                        }
                    }
                }
            }
            lines.push(cur);
        }
        lines
    }

    /// Word-wrap `t` to `max_w`, breaking oversized unspaced tokens (paths, UUIDs, CJK) at char boundaries.
    pub fn wrap(&mut self, t: &str, size: f32, bold: bool, max_w: f32) -> Vec<String> {
        self.wrap_role(t, size, Self::role(bold), max_w)
    }

    /// Monospace wrap `t` to `max_w` (for install logs), breaking long unspaced tokens cleanly.
    pub fn wrap_mono(&mut self, t: &str, size: f32, max_w: f32) -> Vec<String> {
        self.wrap_role(t, size, FontRole::Mono, max_w)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_breaks_long_paths_and_cjk_without_truncation() {
        let Some(mut text) = TextEngine::new(None) else { return };
        let mut surf = ShmSurface::new_offscreen(400, 100);
        let mut p = Painter {
            surf: &mut surf,
            text: &mut text,
            s: 1.0,
            pal: Palette::new(false),
            modern: true,
            pointer: None,
            pressed: None,
            clip_y: None,
        };
        let path = "/tmp/nfua-setup-root-0123456789abcdef/usr/lib/firmware/nvidia/595.45.04/gsp_tu10x.bin";
        let max_w = 180.0;
        let lines = p.wrap(path, 12.0, false, max_w);
        assert!(lines.len() >= 3, "long path should wrap across multiple lines, got {lines:?}");
        assert_eq!(lines.concat(), path, "every character of the path must be preserved");
        for l in &lines {
            assert!(p.text_w(l, 12.0, false) <= max_w + 1.0, "wrapped line {l:?} exceeds max_w={max_w}");
        }

        let prefixed = format!("Failed to write {path}");
        let lines2 = p.wrap(&prefixed, 12.0, false, max_w);
        assert!(lines2.len() >= 4, "prefixed long path should wrap cleanly: {lines2:?}");
        assert!(lines2.join(" ").contains("gsp_tu10x.bin") || lines2.concat().contains("gsp_tu10x.bin"));

        let cjk = "これはスペースを含まない長い日本語のエラーメッセージで文字境界で折り返されます";
        let cjk_lines = p.wrap(cjk, 12.0, false, 120.0);
        assert!(cjk_lines.len() >= 2, "unspaced CJK text must wrap across lines: {cjk_lines:?}");
        assert_eq!(cjk_lines.concat(), cjk, "every CJK character must be preserved");
    }
}
