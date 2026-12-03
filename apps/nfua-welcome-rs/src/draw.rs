//! Crisp 2D rendering primitives, official NFUA OS **C6 — Titanium Neon** palette & Code C
//! plush shapes (`nfua_common_rs::modern_ui`), wallpaper cover-scaler, and Welcome visual
//! cards (`UiStyleCard`, `StyleCard`, `ModeTile`, `FolderStyleTile`, `WallpaperCard`,
//! `Swatch`, `ToggleRow`, Step hero icons) on `nfua_common_rs::shm_surface::ShmSurface`.

use nfua_common_rs::icon_loader::{self, IconPixmap};
use nfua_common_rs::modern_ui::{
    draw_card, draw_toggle_switch, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme;
use std::collections::HashMap;
use std::path::Path;

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub const fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }

    pub const fn right(self) -> i32 {
        self.x + self.w
    }

    pub const fn bottom(self) -> i32 {
        self.y + self.h
    }

    pub fn intersect(self, other: Rect) -> Option<Rect> {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        if x1 > x0 && y1 > y0 {
            Some(Rect::new(x0, y0, x1 - x0, y1 - y0))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub tok: ModernTokens,
    pub stage: Rgb,
    pub card: Rgb,
    pub card_footer: Rgb,
    pub panel: Rgb,
    pub panel_line: Rgb,
    pub heading: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub text_disabled: Rgb,
    pub warn: Rgb,
    pub good: Rgb,
    pub banner: Rgb,
    pub banner_text: Rgb,
    pub step_off: Rgb,
    pub pill_bg: Rgb,
    pub pill_border: Rgb,
    pub tile: Rgb,
    pub tile_line: Rgb,
    pub field: Rgb,
    pub field_border: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_border: Rgb,
    pub hover_list: Rgb,
    pub link: Rgb,
    pub accent: Rgb,
    pub accent_hover: Rgb,
    pub accent_fg: Rgb,
    pub scrim: (u8, u8, u8, u8),
}

pub fn hex_rgb(hex: &str) -> Rgb {
    theme::hex_to_rgb(hex).unwrap_or((56, 152, 255))
}

impl Palette {
    pub fn for_mode(light: bool, accent_override: Option<&str>) -> Self {
        let th = theme::current_theme();
        let accent_hex = accent_override
            .and_then(theme::parse_hex)
            .unwrap_or_else(|| th.accent.clone());
        let tok = ModernTokens::from_mode_accent(light, &accent_hex);
        let accent = tok.accent;
        let accent_fg = tok.accent_ink;
        if light {
            Self {
                tok,
                stage: tok.canvas,
                card: tok.card,
                card_footer: tok.sidebar,
                panel: tok.card2,
                panel_line: tok.border,
                heading: tok.text,
                text: tok.text,
                text_dim: tok.muted,
                text_disabled: mix_rgb(tok.muted, tok.card, 0.45),
                warn: tok.danger,
                good: tok.success,
                banner: mix_rgb(tok.card, tok.warning, 0.16),
                banner_text: (110, 62, 4),
                step_off: tok.muted,
                pill_bg: tok.card2,
                pill_border: tok.border,
                tile: tok.card,
                tile_line: tok.border_strong,
                field: tok.card,
                field_border: tok.border_strong,
                button: tok.card2,
                button_hover: tok.hover,
                button_border: tok.border_strong,
                hover_list: tok.hover,
                link: accent,
                accent,
                accent_hover: mix_rgb(accent, (0, 0, 0), 0.10),
                accent_fg,
                scrim: (245, 246, 249, 198),
            }
        } else {
            // Official C6 — Titanium Neon (Code C plush shapes + high-contrast jet-black armor)
            Self {
                tok,
                stage: tok.canvas,
                card: tok.card,
                card_footer: tok.sidebar,
                panel: tok.card2,
                panel_line: tok.border,
                heading: tok.text,
                text: tok.text,
                text_dim: tok.muted,
                text_disabled: mix_rgb(tok.muted, tok.card, 0.48),
                warn: tok.danger,
                good: tok.success,
                banner: mix_rgb(tok.card, tok.warning, 0.24),
                banner_text: mix_rgb(tok.warning, (255, 255, 255), 0.55),
                step_off: tok.muted,
                pill_bg: tok.card2,
                pill_border: tok.border,
                tile: tok.card2,
                tile_line: tok.border,
                field: tok.sidebar,
                field_border: tok.border_strong,
                button: tok.card2,
                button_hover: tok.hover,
                button_border: tok.border_strong,
                hover_list: tok.hover,
                link: mix_rgb(accent, (255, 255, 255), 0.22),
                accent,
                accent_hover: mix_rgb(accent, (255, 255, 255), 0.14),
                accent_fg,
                scrim: (6, 7, 9, 188),
            }
        }
    }
}

/// True when `r` fits completely inside `clip` (or no clip is active), allowing direct
/// `nfua_common_rs::modern_ui` drawing without scroll overflow.
#[inline]
pub fn is_fully_inside(r: Rect, clip: Option<Rect>) -> bool {
    match clip {
        None => true,
        Some(c) => r.x >= c.x && r.y >= c.y && r.right() <= c.right() && r.bottom() <= c.bottom(),
    }
}

/// Draw a Code C (`12 lpx`) elevated card with crisp 12% top specular rim in dark C6 mode.
#[allow(clippy::too_many_arguments)]
pub fn draw_modern_card(
    surf: &mut ShmSurface,
    r: Rect,
    bg_override: Option<Rgb>,
    border_override: Option<(Rgb, i32)>,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    if r.w <= 0 || r.h <= 0 {
        return;
    }
    let rad = ModernTokens::radius_px(pal.tok.r_card, r.w, r.h, s);
    let default_bw = (1.0 * s).round().max(1.0) as i32;
    let bg = bg_override.unwrap_or(pal.panel);
    let (bcol, bw) = border_override.unwrap_or((pal.panel_line, default_bw));

    if is_fully_inside(r, clip) {
        if bg_override.is_none() && border_override.is_none() && bg == pal.tok.card {
            draw_card(surf, r.x, r.y, r.w, r.h, s, &pal.tok);
            return;
        }
        fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bw, bcol);
        if !pal.tok.is_light && r.w > rad * 2 + 4 {
            let spec = mix_rgb(bg, (255, 255, 255), 0.12);
            surf.fill_rect(r.x + rad, r.y + bw, r.w - rad * 2, default_bw, spec);
        }
    } else {
        fill_round_rect(surf, r, rad as f32, bg, Some((bcol, bw as f32)), clip);
        if !pal.tok.is_light && r.w > rad * 2 + 4 {
            let spec = mix_rgb(bg, (255, 255, 255), 0.12);
            fill_rect_clipped(
                surf,
                Rect::new(r.x + rad, r.y + bw, r.w - rad * 2, default_bw),
                spec,
                clip,
            );
        }
    }
}

/// Draw a Code C full-pill toggle switch (`draw_toggle_switch`) with an adjacent label.
#[allow(clippy::too_many_arguments)]
pub fn draw_toggle_row(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    on: bool,
    enabled: bool,
    hovered: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let px = |v: f32| (v * s).round() as i32;
    let sw = px(36.0).max(20);
    let sh = px(19.0).max(12);
    let sy = r.y + (r.h - sh) / 2;
    let tr = Rect::new(r.x, sy, sw, sh);

    let mut tok = pal.tok;
    if !enabled {
        tok.accent = pal.pill_border;
        tok.border_strong = pal.panel_line;
    } else if hovered && !on {
        tok.border_strong = mix_rgb(pal.tok.border_strong, pal.accent, 0.45);
    }

    if is_fully_inside(tr, clip) {
        draw_toggle_switch(surf, tr.x, tr.y, tr.w, tr.h, on, &tok);
    } else {
        let track = if on { tok.accent } else { tok.border_strong };
        fill_round_rect(surf, tr, (sh / 2) as f32, track, None, clip);
        let pad = (sh / 8).max(2);
        let knob = (sh - pad * 2).max(4);
        let kx = if on { tr.x + tr.w - pad - knob } else { tr.x + pad };
        fill_round_rect(
            surf,
            Rect::new(kx, tr.y + pad, knob, knob),
            (knob / 2) as f32,
            (255, 255, 255),
            None,
            clip,
        );
    }

    let col = if !enabled {
        pal.text_disabled
    } else if hovered {
        pal.heading
    } else {
        pal.text
    };
    let (_, _, lh) = text.line_metrics(12.0, s, FontRole::UiRegular);
    let ty = r.y + (r.h - lh) / 2;
    let max_tw = (r.w - sw - px(10.0)).max(20);
    let elided = text.elide_right(label, max_tw, 12.0, s, FontRole::UiRegular);
    draw_text_clipped(
        surf,
        text,
        &elided,
        r.x + sw + px(9.0),
        ty,
        12.0,
        s,
        FontRole::UiRegular,
        col,
        clip,
    );
}

#[inline]
pub fn blend_pixel(buf: &mut [u8], sw: i32, sh: i32, x: i32, y: i32, rgb: Rgb, alpha: u8) {
    if alpha == 0 || x < 0 || y < 0 || x >= sw || y >= sh {
        return;
    }
    let idx = ((y as usize) * (sw as usize) + (x as usize)) * 4;
    if alpha == 255 {
        buf[idx] = rgb.2;
        buf[idx + 1] = rgb.1;
        buf[idx + 2] = rgb.0;
        buf[idx + 3] = 255;
    } else {
        let a = alpha as u32;
        let inv = 255 - a;
        buf[idx] = ((rgb.2 as u32 * a + buf[idx] as u32 * inv + 127) / 255) as u8;
        buf[idx + 1] = ((rgb.1 as u32 * a + buf[idx + 1] as u32 * inv + 127) / 255) as u8;
        buf[idx + 2] = ((rgb.0 as u32 * a + buf[idx + 2] as u32 * inv + 127) / 255) as u8;
        buf[idx + 3] = 255;
    }
}

/// Signed distance to a rounded box centered at `(0,0)` with half-size `(bx, by)` and corner radius `r`.
#[inline]
fn sd_round_box(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let qx = px.abs() - bx + r;
    let qy = py.abs() - by + r;
    let outside = (qx.max(0.0).hypot(qy.max(0.0))) + qx.max(qy).min(0.0) - r;
    outside
}

pub fn fill_rect_clipped(surf: &mut ShmSurface, r: Rect, rgb: Rgb, clip: Option<Rect>) {
    let full = Rect::new(0, 0, surf.width() as i32, surf.height() as i32);
    let bounds = match clip {
        Some(c) => match r.intersect(c).and_then(|x| x.intersect(full)) {
            Some(b) => b,
            None => return,
        },
        None => match r.intersect(full) {
            Some(b) => b,
            None => return,
        },
    };
    surf.fill_rect(bounds.x, bounds.y, bounds.w, bounds.h, rgb);
}

pub fn fill_round_rect(
    surf: &mut ShmSurface,
    r: Rect,
    radius: f32,
    fill: Rgb,
    border: Option<(Rgb, f32)>,
    clip: Option<Rect>,
) {
    if r.w <= 0 || r.h <= 0 {
        return;
    }
    let rad = radius.max(0.0).min((r.w.min(r.h) as f32) * 0.5);
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let full = Rect::new(0, 0, sw, sh);
    let bounds = match clip {
        Some(c) => match r.intersect(c).and_then(|x| x.intersect(full)) {
            Some(b) => b,
            None => return,
        },
        None => match r.intersect(full) {
            Some(b) => b,
            None => return,
        },
    };
    if rad <= 0.5 {
        surf.fill_rect(bounds.x, bounds.y, bounds.w, bounds.h, fill);
        if let Some((bcol, bw)) = border {
            let t = (bw.round() as i32).max(1);
            // Draw 4 clipped border edges
            fill_rect_clipped(surf, Rect::new(r.x, r.y, r.w, t), bcol, clip);
            fill_rect_clipped(surf, Rect::new(r.x, r.bottom() - t, r.w, t), bcol, clip);
            fill_rect_clipped(surf, Rect::new(r.x, r.y, t, r.h), bcol, clip);
            fill_rect_clipped(surf, Rect::new(r.right() - t, r.y, t, r.h), bcol, clip);
        }
        return;
    }
    let cx = r.x as f32 + r.w as f32 * 0.5;
    let cy = r.y as f32 + r.h as f32 * 0.5;
    let bx = r.w as f32 * 0.5;
    let by = r.h as f32 * 0.5;
    let buf = surf.pixels_mut();
    for py in bounds.y..bounds.bottom() {
        let dy = py as f32 + 0.5 - cy;
        for px in bounds.x..bounds.right() {
            let dx = px as f32 + 0.5 - cx;
            let dist = sd_round_box(dx, dy, bx, by, rad);
            if dist >= 0.75 {
                continue;
            }
            let outer_cov = (0.5 - dist).clamp(0.0, 1.0);
            let a_outer = (outer_cov * 255.0).round() as u8;
            if let Some((bcol, bw)) = border {
                let inner_dist = dist + bw;
                if inner_dist >= 0.5 {
                    blend_pixel(buf, sw, sh, px, py, bcol, a_outer);
                } else if inner_dist <= -0.5 {
                    blend_pixel(buf, sw, sh, px, py, fill, a_outer);
                } else {
                    let t = (inner_dist + 0.5).clamp(0.0, 1.0);
                    let mix = (
                        (fill.0 as f32 * (1.0 - t) + bcol.0 as f32 * t).round() as u8,
                        (fill.1 as f32 * (1.0 - t) + bcol.1 as f32 * t).round() as u8,
                        (fill.2 as f32 * (1.0 - t) + bcol.2 as f32 * t).round() as u8,
                    );
                    blend_pixel(buf, sw, sh, px, py, mix, a_outer);
                }
            } else {
                blend_pixel(buf, sw, sh, px, py, fill, a_outer);
            }
        }
    }
}

pub fn fill_circle(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    radius: f32,
    color: Rgb,
    clip: Option<Rect>,
) {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let r = Rect::new(
        (cx - radius - 1.5).floor() as i32,
        (cy - radius - 1.5).floor() as i32,
        (radius * 2.0 + 4.0).ceil() as i32,
        (radius * 2.0 + 4.0).ceil() as i32,
    );
    let full = Rect::new(0, 0, sw, sh);
    let bounds = match clip {
        Some(c) => match r.intersect(c).and_then(|x| x.intersect(full)) {
            Some(b) => b,
            None => return,
        },
        None => match r.intersect(full) {
            Some(b) => b,
            None => return,
        },
    };
    let buf = surf.pixels_mut();
    for py in bounds.y..bounds.bottom() {
        let dy = py as f32 + 0.5 - cy;
        for px in bounds.x..bounds.right() {
            let dx = px as f32 + 0.5 - cx;
            let dist = dx.hypot(dy) - radius;
            if dist < 0.75 {
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                blend_pixel(buf, sw, sh, px, py, color, (cov * 255.0).round() as u8);
            }
        }
    }
}

pub fn stroke_circle(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    radius: f32,
    thickness: f32,
    color: Rgb,
    clip: Option<Rect>,
) {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let half = thickness * 0.5;
    let r = Rect::new(
        (cx - radius - half - 1.5).floor() as i32,
        (cy - radius - half - 1.5).floor() as i32,
        ((radius + half) * 2.0 + 4.0).ceil() as i32,
        ((radius + half) * 2.0 + 4.0).ceil() as i32,
    );
    let full = Rect::new(0, 0, sw, sh);
    let bounds = match clip {
        Some(c) => match r.intersect(c).and_then(|x| x.intersect(full)) {
            Some(b) => b,
            None => return,
        },
        None => match r.intersect(full) {
            Some(b) => b,
            None => return,
        },
    };
    let buf = surf.pixels_mut();
    for py in bounds.y..bounds.bottom() {
        let dy = py as f32 + 0.5 - cy;
        for px in bounds.x..bounds.right() {
            let dx = px as f32 + 0.5 - cx;
            let dist = (dx.hypot(dy) - radius).abs() - half;
            if dist < 0.75 {
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                blend_pixel(buf, sw, sh, px, py, color, (cov * 255.0).round() as u8);
            }
        }
    }
}

pub fn draw_line(
    surf: &mut ShmSurface,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    thickness: f32,
    color: Rgb,
    clip: Option<Rect>,
) {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let half = (thickness * 0.5).max(0.5);
    let min_x = (x0.min(x1) - half - 1.5).floor() as i32;
    let max_x = (x0.max(x1) + half + 1.5).ceil() as i32;
    let min_y = (y0.min(y1) - half - 1.5).floor() as i32;
    let max_y = (y0.max(y1) + half + 1.5).ceil() as i32;
    let r = Rect::new(min_x, min_y, (max_x - min_x).max(1), (max_y - min_y).max(1));
    let full = Rect::new(0, 0, sw, sh);
    let bounds = match clip {
        Some(c) => match r.intersect(c).and_then(|x| x.intersect(full)) {
            Some(b) => b,
            None => return,
        },
        None => match r.intersect(full) {
            Some(b) => b,
            None => return,
        },
    };
    let vx = x1 - x0;
    let vy = y1 - y0;
    let len2 = vx * vx + vy * vy;
    let buf = surf.pixels_mut();
    for py in bounds.y..bounds.bottom() {
        let fy = py as f32 + 0.5;
        for px in bounds.x..bounds.right() {
            let fx = px as f32 + 0.5;
            let t = if len2 > 1e-6 {
                (((fx - x0) * vx + (fy - y0) * vy) / len2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let cx = x0 + t * vx;
            let cy = y0 + t * vy;
            let dist = (fx - cx).hypot(fy - cy) - half;
            if dist < 0.75 {
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                blend_pixel(buf, sw, sh, px, py, color, (cov * 255.0).round() as u8);
            }
        }
    }
}

pub fn fill_polygon(
    surf: &mut ShmSurface,
    pts: &[(f32, f32)],
    color: Rgb,
    clip: Option<Rect>,
) {
    if pts.len() < 3 {
        return;
    }
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for &(x, y) in pts {
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let r = Rect::new(
        min_x.floor() as i32,
        min_y.floor() as i32,
        (max_x.ceil() - min_x.floor()) as i32 + 1,
        (max_y.ceil() - min_y.floor()) as i32 + 1,
    );
    let full = Rect::new(0, 0, sw, sh);
    let bounds = match clip {
        Some(c) => match r.intersect(c).and_then(|x| x.intersect(full)) {
            Some(b) => b,
            None => return,
        },
        None => match r.intersect(full) {
            Some(b) => b,
            None => return,
        },
    };
    let buf = surf.pixels_mut();
    let n = pts.len();
    for py in bounds.y..bounds.bottom() {
        let fy = py as f32 + 0.5;
        for px in bounds.x..bounds.right() {
            let fx = px as f32 + 0.5;
            let mut inside = false;
            let mut j = n - 1;
            for i in 0..n {
                let (xi, yi) = pts[i];
                let (xj, yj) = pts[j];
                if ((yi > fy) != (yj > fy)) && (fx < (xj - xi) * (fy - yi) / (yj - yi + 1e-9) + xi)
                {
                    inside = !inside;
                }
                j = i;
            }
            if inside {
                blend_pixel(buf, sw, sh, px, py, color, 255);
            }
        }
    }
}

pub fn stroke_polygon(
    surf: &mut ShmSurface,
    pts: &[(f32, f32)],
    thickness: f32,
    color: Rgb,
    clip: Option<Rect>,
) {
    if pts.len() < 2 {
        return;
    }
    for i in 0..pts.len() {
        let (x0, y0) = pts[i];
        let (x1, y1) = pts[(i + 1) % pts.len()];
        draw_line(surf, x0, y0, x1, y1, thickness, color, clip);
    }
}

/// Draw text clipped to `clip` (using `TextEngine` directly onto the BGRA surface).
#[allow(clippy::too_many_arguments)]
pub fn draw_text_clipped(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    s: &str,
    x: i32,
    y: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
    clip: Option<Rect>,
) -> i32 {
    if s.is_empty() {
        return 0;
    }
    let sw = surf.width();
    let sh = surf.height();
    let (ascent, _desc, _lh) = text_engine.line_metrics(logical_px, scale, role);
    let baseline_y = y + ascent;
    if let Some(c) = clip {
        if baseline_y - ascent >= c.bottom() || baseline_y + ascent < c.y {
            return 0;
        }
        let layout = text_engine.layout_line(s, logical_px, scale, role);
        let tw = layout.width_phys;
        if x >= c.x && x + tw <= c.right() && y >= c.y && y + layout.line_height_phys <= c.bottom()
        {
            return text_engine.draw_line_bgra(
                surf.pixels_mut(),
                sw,
                sh,
                x,
                baseline_y,
                c.right(),
                s,
                logical_px,
                scale,
                role,
                color,
            );
        }
        let bw = (tw + 8).max(1) as u32;
        let bh = (layout.line_height_phys + 8).max(1) as u32;
        let mut tmp = vec![0u8; (bw as usize) * (bh as usize) * 4];
        let ox = x;
        let oy = y;
        let dst = surf.pixels_mut();
        for ty in 0..bh as i32 {
            let sy = oy + ty;
            if sy < 0 || sy >= sh as i32 {
                continue;
            }
            for tx in 0..bw as i32 {
                let sx = ox + tx;
                if sx < 0 || sx >= sw as i32 {
                    continue;
                }
                let si = ((sy as usize) * (sw as usize) + (sx as usize)) * 4;
                let di = ((ty as usize) * (bw as usize) + (tx as usize)) * 4;
                tmp[di..di + 4].copy_from_slice(&dst[si..si + 4]);
            }
        }
        text_engine.draw_line_bgra(&mut tmp, bw, bh, 0, ascent, bw as i32, s, logical_px, scale, role, color);
        for ty in 0..bh as i32 {
            let sy = oy + ty;
            if sy < c.y || sy >= c.bottom() || sy < 0 || sy >= sh as i32 {
                continue;
            }
            for tx in 0..bw as i32 {
                let sx = ox + tx;
                if sx < c.x || sx >= c.right() || sx < 0 || sx >= sw as i32 {
                    continue;
                }
                let si = ((ty as usize) * (bw as usize) + (tx as usize)) * 4;
                let di = ((sy as usize) * (sw as usize) + (sx as usize)) * 4;
                dst[di..di + 4].copy_from_slice(&tmp[si..si + 4]);
            }
        }
        return tw;
    }
    text_engine.draw_line_bgra(
        surf.pixels_mut(),
        sw,
        sh,
        x,
        baseline_y,
        sw as i32,
        s,
        logical_px,
        scale,
        role,
        color,
    )
}

/// Word-wrap text into lines fitting within `max_w_phys` physical pixels.
pub fn wrap_lines(
    text_engine: &mut TextEngine,
    text: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    max_w_phys: i32,
) -> Vec<String> {
    let mut out = Vec::new();
    let max_w = max_w_phys.max(20);
    for para in text.split('\n') {
        if para.trim().is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if text_engine.measure_width(&cand, logical_px, scale, role) <= max_w {
                cur = cand;
            } else {
                if !cur.is_empty() {
                    out.push(cur);
                }
                cur = word.to_string();
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Decoded active-region image (cropped free of transparent letterbox bars).
pub struct DecodedImage {
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

impl DecodedImage {
    pub fn decode_file(path: &str, max_side: u32) -> Option<Self> {
        let pm = icon_loader::decode_icon_file(Path::new(path), max_side)?;
        Self::from_icon_pixmap(pm)
    }

    fn from_icon_pixmap(pm: IconPixmap) -> Option<Self> {
        let w = pm.w as usize;
        let h = pm.h as usize;
        if w == 0 || h == 0 {
            return None;
        }
        let mut min_x = w;
        let mut min_y = h;
        let mut max_x = 0usize;
        let mut max_y = 0usize;
        for y in 0..h {
            for x in 0..w {
                if pm.rgba[(y * w + x) * 4 + 3] > 0 {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        if max_x < min_x || max_y < min_y {
            return None;
        }
        let cw = max_x - min_x + 1;
        let ch = max_y - min_y + 1;
        let mut rgba = vec![0u8; cw * ch * 4];
        for y in 0..ch {
            let src_row = ((min_y + y) * w + min_x) * 4;
            let dst_row = y * cw * 4;
            rgba[dst_row..dst_row + cw * 4].copy_from_slice(&pm.rgba[src_row..src_row + cw * 4]);
        }
        Some(Self {
            w: cw as u32,
            h: ch as u32,
            rgba,
        })
    }
}

/// Cache of decoded PNG wallpapers for backdrop and thumbnail previews.
#[derive(Default)]
pub struct WallpaperCache {
    decoded: HashMap<(String, u32), DecodedImage>,
}

impl WallpaperCache {
    pub fn insert(&mut self, path: String, max_side: u32, img: DecodedImage) {
        self.decoded.insert((path, max_side), img);
    }

    pub fn get_cached(&self, path: &str, max_side: u32) -> Option<&DecodedImage> {
        self.decoded.get(&(path.to_string(), max_side))
    }
}

/// Cover-scale a `DecodedImage` into `dst_rect` with optional rounded corners and optional scrim.
#[allow(clippy::too_many_arguments)]
pub fn blit_image_cover(
    surf: &mut ShmSurface,
    img: &DecodedImage,
    dst: Rect,
    radius: f32,
    scrim: Option<(u8, u8, u8, u8)>,
    clip: Option<Rect>,
) {
    if dst.w <= 0 || dst.h <= 0 || img.w == 0 || img.h == 0 {
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let full = Rect::new(0, 0, sw, sh);
    let bounds = match clip {
        Some(c) => match dst.intersect(c).and_then(|x| x.intersect(full)) {
            Some(b) => b,
            None => return,
        },
        None => match dst.intersect(full) {
            Some(b) => b,
            None => return,
        },
    };
    let iw = img.w as f32;
    let ih = img.h as f32;
    let dw = dst.w as f32;
    let dh = dst.h as f32;
    let scale = (dw / iw).max(dh / ih);
    let scaled_w = iw * scale;
    let scaled_h = ih * scale;
    let off_x = (scaled_w - dw) * 0.5;
    let off_y = (scaled_h - dh) * 0.5;

    let rad = radius.max(0.0).min((dst.w.min(dst.h) as f32) * 0.5);
    let cx = dst.x as f32 + dw * 0.5;
    let cy = dst.y as f32 + dh * 0.5;
    let bx = dw * 0.5;
    let by = dh * 0.5;

    let buf = surf.pixels_mut();
    for py in bounds.y..bounds.bottom() {
        let sy_f = ((py - dst.y) as f32 + off_y) / scale;
        let sy = (sy_f.floor() as i32).clamp(0, img.h as i32 - 1) as usize;
        let dy = py as f32 + 0.5 - cy;
        for px in bounds.x..bounds.right() {
            let cov = if rad > 0.5 {
                let dx = px as f32 + 0.5 - cx;
                let dist = sd_round_box(dx, dy, bx, by, rad);
                if dist >= 0.75 {
                    continue;
                }
                (0.5 - dist).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let sx_f = ((px - dst.x) as f32 + off_x) / scale;
            let sx = (sx_f.floor() as i32).clamp(0, img.w as i32 - 1) as usize;
            let si = (sy * img.w as usize + sx) * 4;
            let mut r = img.rgba[si];
            let mut g = img.rgba[si + 1];
            let mut b = img.rgba[si + 2];
            if let Some((sr, sg, sb, sa)) = scrim {
                let a = sa as u32;
                let inv = 255 - a;
                r = ((sr as u32 * a + r as u32 * inv + 127) / 255) as u8;
                g = ((sg as u32 * a + g as u32 * inv + 127) / 255) as u8;
                b = ((sb as u32 * a + b as u32 * inv + 127) / 255) as u8;
            }
            blend_pixel(buf, sw, sh, px, py, (r, g, b), (cov * 255.0).round() as u8);
        }
    }
}

/// Draw step hero vector icons (40×40 logical px, accent tinted) matching `nfua-welcome`.
pub fn draw_step_hero_icon(surf: &mut ShmSurface, step_key: &str, r: Rect, color: Rgb, s: f32) {
    let px = |v: f32| v * s;
    let lw = px(2.2).max(1.5);
    match step_key {
        "network" => {
            // Wi-Fi arcs + center dot
            let cx = r.x as f32 + r.w as f32 * 0.5;
            let cy = r.y as f32 + r.h as f32 * 0.76;
            fill_circle(surf, cx, cy, px(3.0), color, None);
            for rad in [px(9.0), px(15.0), px(21.0)] {
                let steps = 28;
                let a0 = -std::f32::consts::FRAC_PI_4 * 3.0;
                let a1 = -std::f32::consts::FRAC_PI_4;
                for i in 0..steps {
                    let t0 = a0 + (a1 - a0) * (i as f32 / steps as f32);
                    let t1 = a0 + (a1 - a0) * ((i + 1) as f32 / steps as f32);
                    draw_line(
                        surf,
                        cx + rad * t0.cos(),
                        cy + rad * t0.sin(),
                        cx + rad * t1.cos(),
                        cy + rad * t1.sin(),
                        lw,
                        color,
                        None,
                    );
                }
            }
        }
        "keyboard" => {
            // Crisp keyboard outline with key caps (matching shot_py_dark.png)
            let kr = Rect::new(
                r.x + px(2.0) as i32,
                r.y + px(8.0) as i32,
                r.w - px(4.0) as i32,
                r.h - px(16.0) as i32,
            );
            let sw = surf.width() as i32;
            let sh = surf.height() as i32;
            // Stroke rounded box
            let cx = kr.x as f32 + kr.w as f32 * 0.5;
            let cy = kr.y as f32 + kr.h as f32 * 0.5;
            let bx = kr.w as f32 * 0.5;
            let by = kr.h as f32 * 0.5;
            let rad = px(4.5);
            let buf = surf.pixels_mut();
            for py in kr.y.max(0)..kr.bottom().min(sh) {
                let dy = py as f32 + 0.5 - cy;
                for px_i in kr.x.max(0)..kr.right().min(sw) {
                    let dx = px_i as f32 + 0.5 - cx;
                    let d = sd_round_box(dx, dy, bx, by, rad);
                    if d <= 0.5 && d >= -(lw + 0.5) {
                        let cov = (0.5 - d).min(d + lw + 0.5).clamp(0.0, 1.0);
                        blend_pixel(buf, sw, sh, px_i, py, color, (cov * 255.0).round() as u8);
                    }
                }
            }
            // Keycap dots: 2 rows of 5 keys + spacebar
            let kw = px(3.2).round() as i32;
            let kh = px(3.0).round() as i32;
            let gap_x = px(2.5).round() as i32;
            let row_w = 5 * kw + 4 * gap_x;
            let kx0 = kr.x + (kr.w - row_w) / 2;
            let ky0 = kr.y + px(5.0).round() as i32;
            let ky1 = ky0 + kh + px(3.0).round() as i32;
            for col in 0..5 {
                let x = kx0 + col * (kw + gap_x);
                surf.fill_rect(x, ky0, kw, kh, color);
                surf.fill_rect(x, ky1, kw, kh, color);
            }
            // Spacebar
            let sp_w = px(15.0).round() as i32;
            let sp_x = kr.x + (kr.w - sp_w) / 2;
            let sp_y = ky1 + kh + px(3.0).round() as i32;
            surf.fill_rect(sp_x, sp_y, sp_w, px(2.8).round() as i32, color);
        }
        "look" => {
            // Paint brush silhouette (matching shot_py_look_dark.png)
            let bx = r.x as f32 + px(8.0);
            let by = r.y as f32 + px(4.0);
            let bw = px(24.0);
            let bh = px(18.0);
            // Brush head box
            draw_line(surf, bx, by, bx + bw, by, lw, color, None);
            draw_line(surf, bx, by, bx, by + bh, lw, color, None);
            draw_line(surf, bx + bw, by, bx + bw, by + bh, lw, color, None);
            draw_line(surf, bx, by + bh * 0.62, bx + bw, by + bh * 0.62, lw, color, None);
            // Bristle notches
            draw_line(surf, bx + bw * 0.35, by, bx + bw * 0.35, by + px(5.0), lw * 0.85, color, None);
            draw_line(surf, bx + bw * 0.65, by, bx + bw * 0.65, by + px(4.0), lw * 0.85, color, None);
            // Taper to handle
            let hx = bx + bw * 0.5;
            let hy0 = by + bh;
            let hy1 = r.y as f32 + px(35.0);
            let hw = px(4.0);
            draw_line(surf, bx, hy0, hx - hw, hy0 + px(4.0), lw, color, None);
            draw_line(surf, bx + bw, hy0, hx + hw, hy0 + px(4.0), lw, color, None);
            draw_line(surf, hx - hw, hy0 + px(4.0), hx - hw, hy1, lw, color, None);
            draw_line(surf, hx + hw, hy0 + px(4.0), hx + hw, hy1, lw, color, None);
            draw_line(surf, hx - hw, hy1, hx + hw, hy1, lw, color, None);
        }
        "extras" => {
            // 2×2 tiles + top-right plus (matching shot_py_extras_dark.png)
            let sz = px(13.0).round() as i32;
            let gap = px(3.0).round() as i32;
            let x0 = r.x + px(5.0).round() as i32;
            let y0 = r.y + px(5.0).round() as i32;
            let stroke_box = |surf: &mut ShmSurface, bx: i32, by: i32| {
                let sw = surf.width() as i32;
                let sh = surf.height() as i32;
                let cx = bx as f32 + sz as f32 * 0.5;
                let cy = by as f32 + sz as f32 * 0.5;
                let hx = sz as f32 * 0.5;
                let rad = px(2.5);
                let buf = surf.pixels_mut();
                for py in by.max(0)..(by + sz).min(sh) {
                    let dy = py as f32 + 0.5 - cy;
                    for px_i in bx.max(0)..(bx + sz).min(sw) {
                        let dx = px_i as f32 + 0.5 - cx;
                        let d = sd_round_box(dx, dy, hx, hx, rad);
                        if d <= 0.5 && d >= -(lw + 0.5) {
                            let cov = (0.5 - d).min(d + lw + 0.5).clamp(0.0, 1.0);
                            blend_pixel(buf, sw, sh, px_i, py, color, (cov * 255.0).round() as u8);
                        }
                    }
                }
            };
            stroke_box(surf, x0, y0);
            stroke_box(surf, x0, y0 + sz + gap);
            stroke_box(surf, x0 + sz + gap, y0 + sz + gap);
            // Plus sign in top-right quadrant
            let pcx = (x0 + sz + gap) as f32 + sz as f32 * 0.5;
            let pcy = y0 as f32 + sz as f32 * 0.5;
            let arm = px(5.5);
            draw_line(surf, pcx - arm, pcy, pcx + arm, pcy, lw, color, None);
            draw_line(surf, pcx, pcy - arm, pcx, pcy + arm, lw, color, None);
        }
        "done" => {
            let cx = r.x as f32 + r.w as f32 * 0.5;
            let cy = r.y as f32 + r.h as f32 * 0.5;
            stroke_circle(surf, cx, cy, px(16.0), lw, color, None);
            draw_line(
                surf,
                cx - px(7.0),
                cy + px(0.5),
                cx - px(2.0),
                cy + px(5.5),
                lw * 1.1,
                color,
                None,
            );
            draw_line(
                surf,
                cx - px(2.0),
                cy + px(5.5),
                cx + px(8.0),
                cy - px(5.5),
                lw * 1.1,
                color,
                None,
            );
        }
        _ => {}
    }
}

/// Draw prominent 1-click Shell UI Design card (`Classic` vs `Modern (Titanium Neon)`).
#[allow(clippy::too_many_arguments)]
pub fn draw_ui_style_card(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    ui_style_id: &str,
    title: &str,
    desc: &str,
    checked: bool,
    hovered: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let px = |v: f32| (v * s).round() as i32;
    let pxf = |v: f32| v * s;
    let bg = if checked {
        pal.tok.accent_soft
    } else if hovered {
        pal.tok.hover
    } else {
        pal.panel
    };
    let bcol = if checked {
        pal.accent
    } else if hovered {
        pal.tok.border_strong
    } else {
        pal.panel_line
    };
    let bw = if checked { px(2.0).max(2) } else { px(1.0).max(1) };
    draw_modern_card(surf, r, Some(bg), Some((bcol, bw)), pal, s, clip);

    // Visual desktop/flyout preview strip (spacious ~16:9-style desktop proportion)
    let scr = Rect::new(r.x + px(12.0), r.y + px(10.0), r.w - px(24.0), px(108.0));
    let is_modern = ui_style_id == "modern";
    let scr_r = if is_modern { pxf(8.0) } else { pxf(4.0) };
    let scr_bg = if is_modern && !pal.tok.is_light {
        (0x06, 0x07, 0x09)
    } else {
        pal.stage
    };
    fill_round_rect(
        surf,
        scr,
        scr_r,
        scr_bg,
        Some((if checked { pal.accent } else { pal.panel_line }, pxf(1.0).max(1.0))),
        clip,
    );

    if is_modern {
        // Modern (Titanium Neon): floating plush rounded Search / Action Center cards + specular rims
        let bar = Rect::new(scr.x + px(8.0), scr.bottom() - px(16.0), scr.w - px(16.0), px(12.0));
        fill_round_rect(surf, bar, pxf(5.0), pal.card, Some((pal.panel_line, pxf(1.0).max(1.0))), clip);
        // Rule #1: Sharp 90° Start emblem inside taskbar preview
        let st_sz = px(6.0).max(3);
        fill_rect_clipped(
            surf,
            Rect::new(bar.x + px(7.0), bar.y + (bar.h - st_sz) / 2, st_sz, st_sz),
            pal.accent,
            clip,
        );
        // Rounded pill taskbar icons
        for k in 1..=3 {
            let ix = bar.x + px(7.0) + k * (st_sz + px(5.0));
            fill_round_rect(
                surf,
                Rect::new(ix, bar.y + (bar.h - st_sz) / 2, st_sz, st_sz),
                pxf(2.0),
                pal.text_dim,
                None,
                clip,
            );
        }
        // Floating rounded Search flyout card (left-center)
        let fl_w = ((scr.w as f32) * 0.44).round() as i32;
        let fl_h = px(74.0);
        let fl = Rect::new(scr.x + px(12.0), scr.y + px(9.0), fl_w, fl_h);
        fill_round_rect(
            surf,
            fl,
            pxf(8.0),
            pal.card,
            Some((if checked { pal.accent } else { pal.tok.border_strong }, pxf(1.0).max(1.0))),
            clip,
        );
        if !pal.tok.is_light && fl.w > px(14.0) {
            let spec = mix_rgb(pal.card, (255, 255, 255), 0.14);
            fill_rect_clipped(surf, Rect::new(fl.x + px(6.0), fl.y + 1, fl.w - px(12.0), 1), spec, clip);
        }
        // Search pill inside flyout
        fill_round_rect(
            surf,
            Rect::new(fl.x + px(8.0), fl.y + px(8.0), fl.w - px(16.0), px(12.0)),
            pxf(6.0),
            pal.field,
            Some((pal.accent, pxf(1.0).max(1.0))),
            clip,
        );
        // Result pill rows
        for row_i in 0..4 {
            let ry = fl.y + px(27.0) + row_i * px(11.0);
            fill_round_rect(
                surf,
                Rect::new(fl.x + px(8.0), ry, fl.w - px(22.0), px(6.0).max(2)),
                pxf(3.0),
                if row_i == 0 { pal.accent } else { pal.tok.border_strong },
                None,
                clip,
            );
        }
        // Floating Action Center / Quick Tiles card (right)
        let ac_w = ((scr.w as f32) * 0.36).round() as i32;
        let ac = Rect::new(scr.right() - ac_w - px(12.0), scr.y + px(9.0), ac_w, fl_h);
        fill_round_rect(
            surf,
            ac,
            pxf(8.0),
            pal.card,
            Some((pal.tok.border_strong, pxf(1.0).max(1.0))),
            clip,
        );
        if !pal.tok.is_light && ac.w > px(14.0) {
            let spec = mix_rgb(pal.card, (255, 255, 255), 0.14);
            fill_rect_clipped(surf, Rect::new(ac.x + px(6.0), ac.y + 1, ac.w - px(12.0), 1), spec, clip);
        }
        let tile_w = (ac.w - px(18.0)) / 2;
        let tile_h = px(16.0);
        for rr in 0..3 {
            for cc in 0..2 {
                let tc = if rr == 0 && cc == 0 { pal.accent } else { pal.panel };
                fill_round_rect(
                    surf,
                    Rect::new(
                        ac.x + px(6.0) + cc * (tile_w + px(6.0)),
                        ac.y + px(9.0) + rr * (tile_h + px(6.0)),
                        tile_w.max(4),
                        tile_h,
                    ),
                    pxf(4.0),
                    tc,
                    None,
                    clip,
                );
            }
        }
    } else {
        // Classic: sharp flush taskbar + sharp docked Search & flyout panels (0px corners)
        let bar = Rect::new(scr.x + 1, scr.bottom() - px(14.0), (scr.w - 2).max(1), px(13.0));
        fill_rect_clipped(surf, bar, pal.card_footer, clip);
        let st_sz = px(6.0).max(3);
        fill_rect_clipped(
            surf,
            Rect::new(bar.x + px(6.0), bar.y + (bar.h - st_sz) / 2, st_sz, st_sz),
            pal.accent,
            clip,
        );
        for k in 1..=3 {
            fill_rect_clipped(
                surf,
                Rect::new(bar.x + px(6.0) + k * (st_sz + px(4.0)), bar.y + (bar.h - st_sz) / 2, st_sz, st_sz),
                pal.text_dim,
                clip,
            );
        }
        // Sharp docked Search/Start panel on left
        let fl_w = ((scr.w as f32) * 0.42).round() as i32;
        let fl_h = px(78.0);
        let fl = Rect::new(scr.x + px(5.0), bar.y - fl_h, fl_w, fl_h);
        fill_rect_clipped(surf, fl, pal.card, clip);
        let t = px(1.0).max(1);
        let fbc = if checked { pal.accent } else { pal.panel_line };
        fill_rect_clipped(surf, Rect::new(fl.x, fl.y, fl.w, t), fbc, clip);
        fill_rect_clipped(surf, Rect::new(fl.x, fl.y, t, fl.h), fbc, clip);
        fill_rect_clipped(surf, Rect::new(fl.right() - t, fl.y, t, fl.h), fbc, clip);
        for row_i in 0..5 {
            let ry = fl.y + px(10.0) + row_i * px(13.0);
            fill_rect_clipped(
                surf,
                Rect::new(fl.x + px(8.0), ry, fl.w - px(20.0), px(5.0).max(2)),
                if row_i == 0 { pal.accent } else { pal.tok.border_strong },
                clip,
            );
        }
        // Sharp docked flyout on right
        let ac_w = ((scr.w as f32) * 0.34).round() as i32;
        let ac = Rect::new(scr.right() - ac_w - px(5.0), scr.y + px(6.0), ac_w, bar.y - scr.y - px(6.0));
        fill_rect_clipped(surf, ac, pal.card, clip);
        fill_rect_clipped(surf, Rect::new(ac.x, ac.y, ac.w, t), pal.panel_line, clip);
        fill_rect_clipped(surf, Rect::new(ac.x, ac.y, t, ac.h), pal.panel_line, clip);
        fill_rect_clipped(surf, Rect::new(ac.right() - t, ac.y, t, ac.h), pal.panel_line, clip);
        let tile_w = (ac.w - px(16.0)) / 2;
        let tile_h = px(16.0);
        for rr in 0..3 {
            for cc in 0..2 {
                let tc = if rr == 0 && cc == 0 { pal.accent } else { pal.panel };
                fill_rect_clipped(
                    surf,
                    Rect::new(
                        ac.x + px(6.0) + cc * (tile_w + px(4.0)),
                        ac.bottom() - px(64.0) + rr * (tile_h + px(5.0)),
                        tile_w.max(4),
                        tile_h,
                    ),
                    tc,
                    clip,
                );
            }
        }
    }

    // Active full-pill badge in top-right of text header
    let title_y = scr.bottom() + px(8.0);
    let badge_w = if checked {
        let lbl = "Active";
        let tw = text.measure_width(lbl, 9.5, s, FontRole::UiBold);
        let (_, _, blh) = text.line_metrics(9.5, s, FontRole::UiBold);
        let bw_p = tw + px(14.0);
        let bh_p = blh + px(4.0);
        let br = Rect::new(r.right() - px(12.0) - bw_p, title_y, bw_p, bh_p);
        fill_round_rect(surf, br, (bh_p / 2) as f32, pal.accent, None, clip);
        draw_text_clipped(
            surf,
            text,
            lbl,
            br.x + px(7.0),
            br.y + (br.h - blh) / 2,
            9.5,
            s,
            FontRole::UiBold,
            pal.accent_fg,
            clip,
        );
        bw_p + px(8.0)
    } else {
        0
    };

    let title_el = text.elide_right(title, (r.w - px(24.0) - badge_w).max(px(60.0)), 12.0, s, FontRole::UiBold);
    let (_, _, tlh) = text.line_metrics(12.0, s, FontRole::UiBold);
    draw_text_clipped(
        surf,
        text,
        &title_el,
        r.x + px(12.0),
        title_y,
        12.0,
        s,
        FontRole::UiBold,
        if checked { pal.heading } else { pal.text },
        clip,
    );

    let desc_lines = wrap_lines(text, desc, 9.5, s, FontRole::UiRegular, r.w - px(24.0));
    let (_, _, dlh) = text.line_metrics(9.5, s, FontRole::UiRegular);
    let mut dy = title_y + tlh + px(3.0);
    for line in desc_lines.iter().take(2) {
        draw_text_clipped(
            surf,
            text,
            line,
            r.x + px(12.0),
            dy,
            9.5,
            s,
            FontRole::UiRegular,
            pal.text_dim,
            clip,
        );
        dy += dlh + px(1.0);
    }
}

/// Draw `StyleCard` (Classic Desktop / Modern Centered) with live `corner_radius` preview.
#[allow(clippy::too_many_arguments)]
pub fn draw_style_card(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    style_id: &str,
    title: &str,
    subtitle: &str,
    checked: bool,
    hovered: bool,
    corner_radius: i32,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let px = |v: f32| (v * s).round() as i32;
    let pxf = |v: f32| v * s;
    let bg = if checked {
        pal.tok.accent_soft
    } else if hovered {
        pal.tok.hover
    } else {
        pal.panel
    };
    let bcol = if checked {
        pal.accent
    } else if hovered {
        pal.tok.border_strong
    } else {
        pal.panel_line
    };
    let bw = if checked { px(2.0).max(2) } else { px(1.0).max(1) };
    draw_modern_card(surf, r, Some(bg), Some((bcol, bw)), pal, s, clip);

    // Mini screen area (spacious desktop proportion)
    let scr = Rect::new(r.x + px(12.0), r.y + px(10.0), r.w - px(24.0), px(104.0));
    fill_round_rect(
        surf,
        scr,
        pxf(5.0),
        pal.stage,
        Some((pal.panel_line, pxf(1.0).max(1.0))),
        clip,
    );

    // Window inside mini screen
    let win = if style_id == "classic" {
        Rect::new(
            scr.x + px(92.0),
            scr.y + px(10.0),
            (scr.w - px(108.0)).max(px(60.0)),
            px(66.0),
        )
    } else {
        Rect::new(
            scr.x + px(28.0),
            scr.y + px(10.0),
            (scr.w - px(56.0)).max(px(60.0)),
            px(66.0),
        )
    };
    let win_r = match corner_radius {
        0 => 0.0,
        4 => pxf(3.0),
        8 => pxf(6.0),
        12 => pxf(9.0),
        other => pxf((other as f32 * 0.75).max(0.0)),
    };
    fill_round_rect(
        surf,
        win,
        win_r,
        pal.card,
        Some((pal.panel_line, pxf(1.0).max(1.0))),
        clip,
    );
    // Titlebar of mini window
    let tb_col = if checked { pal.accent } else { pal.pill_border };
    let tb = Rect::new(win.x + 1, win.y + 1, (win.w - 2).max(1), px(12.0));
    fill_round_rect(surf, tb, (win_r - 1.0).max(0.0), tb_col, None, clip);
    // Window control dots on right
    let d_sz = pxf(2.2);
    let d_gap = pxf(7.0);
    let x0 = win.right() as f32 - pxf(8.0) - 2.0 * d_gap;
    let dy = win.y as f32 + pxf(6.5);
    for k in 0..3 {
        fill_circle(surf, x0 + k as f32 * d_gap, dy, d_sz, (255, 255, 255), clip);
    }

    // Taskbar strip at bottom of mini screen
    let bar = Rect::new(scr.x + 1, scr.bottom() - px(14.0), (scr.w - 2).max(1), px(14.0));
    fill_rect_clipped(surf, bar, pal.card_footer, clip);
    let ic_sz = px(7.0).max(3);
    let ic_gap = px(4.0).max(2);
    let count = 4;
    let bx = if style_id == "classic" {
        bar.x + px(7.0)
    } else {
        let total = count * ic_sz + (count - 1) * ic_gap;
        bar.x + (bar.w - total) / 2
    };
    for k in 0..count {
        let col = if k == 0 { pal.accent } else { pal.text_dim };
        let ir = Rect::new(bx + k * (ic_sz + ic_gap), bar.y + (bar.h - ic_sz) / 2, ic_sz, ic_sz);
        if k == 0 {
            fill_rect_clipped(surf, ir, col, clip);
        } else {
            fill_round_rect(surf, ir, pxf(1.5), col, None, clip);
        }
    }

    // Mini Start menu above Start button
    let sm_border = if checked { pal.accent } else { pal.panel_line };
    if style_id == "classic" {
        let sm = Rect::new(scr.x + px(7.0), bar.y - px(74.0), px(74.0), px(72.0));
        let lw = px(44.0);
        fill_rect_clipped(surf, Rect::new(sm.x, sm.y, lw, sm.h), pal.card, clip);
        fill_rect_clipped(surf, Rect::new(sm.x + lw, sm.y, sm.w - lw, sm.h), pal.panel, clip);
        for row_i in 0..5 {
            let ry = sm.y + px(8.0) + row_i * px(12.0);
            fill_rect_clipped(
                surf,
                Rect::new(sm.x + px(5.0), ry, px(6.0), px(6.0)),
                if row_i == 0 { pal.accent } else { pal.text_dim },
                clip,
            );
            fill_rect_clipped(
                surf,
                Rect::new(sm.x + px(14.0), ry + px(1.5), px(24.0), px(3.0).max(2)),
                pal.pill_border,
                clip,
            );
        }
        for row_i in 0..4 {
            let ry = sm.y + px(8.0) + row_i * px(11.0);
            fill_rect_clipped(
                surf,
                Rect::new(sm.x + lw + px(5.0), ry, px(18.0), px(3.0).max(2)),
                pal.text_dim,
                clip,
            );
        }
        fill_rect_clipped(
            surf,
            Rect::new(sm.x + lw + px(6.0), sm.bottom() - px(12.0), px(16.0), px(6.0)),
            if checked { pal.accent } else { pal.pill_border },
            clip,
        );
        // Divider & border
        fill_rect_clipped(surf, Rect::new(sm.x + lw, sm.y, px(1.0).max(1), sm.h), pal.panel_line, clip);
        let t = px(1.0).max(1);
        fill_rect_clipped(surf, Rect::new(sm.x, sm.y, sm.w, t), sm_border, clip);
        fill_rect_clipped(surf, Rect::new(sm.x, sm.bottom() - t, sm.w, t), sm_border, clip);
        fill_rect_clipped(surf, Rect::new(sm.x, sm.y, t, sm.h), sm_border, clip);
        fill_rect_clipped(surf, Rect::new(sm.right() - t, sm.y, t, sm.h), sm_border, clip);
    } else {
        let sm_w = px(116.0);
        let sm_h = px(68.0);
        let sm = Rect::new(
            scr.x + (scr.w - sm_w) / 2,
            bar.y - sm_h - px(3.0),
            sm_w,
            sm_h,
        );
        fill_round_rect(
            surf,
            sm,
            pxf(7.0),
            pal.card,
            Some((sm_border, pxf(1.0).max(1.0))),
            clip,
        );
        // Search pill
        fill_round_rect(
            surf,
            Rect::new(sm.x + px(10.0), sm.y + px(8.0), sm.w - px(20.0), px(8.0).max(3)),
            pxf(4.0),
            pal.pill_bg,
            None,
            clip,
        );
        // 4x2 grid of pinned tiles
        let tile_sz = px(15.0).max(4);
        let gx_gap = px(8.0).max(2);
        let gy_gap = px(7.0).max(2);
        let grid_w = 4 * tile_sz + 3 * gx_gap;
        let gx0 = sm.x + (sm.w - grid_w) / 2;
        let gy0 = sm.y + px(22.0);
        for rr in 0..2 {
            for cc in 0..4 {
                let col = if rr == 0 && cc == 0 {
                    pal.accent
                } else if rr == 0 {
                    pal.text_dim
                } else {
                    pal.pill_border
                };
                fill_round_rect(
                    surf,
                    Rect::new(
                        gx0 + cc * (tile_sz + gx_gap),
                        gy0 + rr * (tile_sz + gy_gap),
                        tile_sz,
                        tile_sz,
                    ),
                    pxf(3.0),
                    col,
                    None,
                    clip,
                );
            }
        }
    }

    // Title & subtitle (positioned cleanly below the 104 lpx preview box, zero overlap)
    let title_col = if checked { pal.heading } else { pal.text };
    let max_tw = (r.w - px(24.0)).max(px(40.0));
    let title_y = scr.bottom() + px(10.0);
    let (_, _, tlh) = text.line_metrics(11.5, s, FontRole::UiBold);
    let sub_y = title_y + tlh + px(3.0);
    let t_el = text.elide_right(title, max_tw, 11.5, s, FontRole::UiBold);
    let sub_el = text.elide_right(subtitle, max_tw, 9.5, s, FontRole::UiRegular);
    draw_text_clipped(
        surf,
        text,
        &t_el,
        r.x + px(12.0),
        title_y,
        11.5,
        s,
        FontRole::UiBold,
        title_col,
        clip,
    );
    draw_text_clipped(
        surf,
        text,
        &sub_el,
        r.x + px(12.0),
        sub_y,
        9.5,
        s,
        FontRole::UiRegular,
        pal.text_dim,
        clip,
    );
}

/// Draw `ModeTile` (Dark / Light preview tile).
#[allow(clippy::too_many_arguments)]
pub fn draw_mode_tile(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    preview_light: bool,
    label: &str,
    checked: bool,
    hovered: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let px = |v: f32| (v * s).round() as i32;
    let pxf = |v: f32| v * s;
    let bg = if checked {
        pal.tok.accent_soft
    } else if hovered {
        pal.tok.hover
    } else {
        pal.tile
    };
    let bcol = if checked {
        pal.accent
    } else if hovered {
        pal.tok.border_strong
    } else {
        pal.tile_line
    };
    let bw = if checked { px(2.0).max(2) } else { px(1.0).max(1) };
    draw_modern_card(surf, r, Some(bg), Some((bcol, bw)), pal, s, clip);

    let tp = Palette::for_mode(preview_light, None);
    let scr = Rect::new(r.x + px(10.0), r.y + px(8.0), r.w - px(20.0), px(42.0));
    fill_round_rect(surf, scr, pxf(4.0), tp.stage, None, clip);
    fill_rect_clipped(
        surf,
        Rect::new(scr.x, scr.bottom() - px(7.0), scr.w, px(7.0)),
        tp.card_footer,
        clip,
    );
    fill_rect_clipped(
        surf,
        Rect::new(scr.x + px(3.0), scr.bottom() - px(5.0), px(4.0), px(4.0)),
        pal.accent,
        clip,
    );
    let win_w = ((scr.w as f32) * 0.58).round() as i32;
    let win = Rect::new(scr.x + px(14.0), scr.y + px(7.0), win_w, px(24.0));
    fill_rect_clipped(surf, win, tp.card, clip);
    fill_rect_clipped(surf, Rect::new(win.x, win.y, win.w, px(5.0)), pal.accent, clip);

    let role = if checked {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let tw = text.measure_width(label, 11.0, s, role);
    let (_, _, lh) = text.line_metrics(11.0, s, role);
    let tx = r.x + (r.w - tw) / 2;
    let ty = r.y + px(52.0) + (px(22.0) - lh) / 2;
    draw_text_clipped(surf, text, label, tx, ty, 11.0, s, role, pal.text, clip);
}

/// Draw `FolderStyleTile` (Classic / Rounded with 7px radius vs Esports with strictly 0px sharp corners).
#[allow(clippy::too_many_arguments)]
pub fn draw_folder_style_tile(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    folder_id: &str,
    title: &str,
    checked: bool,
    hovered: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let pxf = |v: f32| v * s;
    let px = |v: f32| (v * s).round() as i32;
    let bg = if checked {
        pal.tok.accent_soft
    } else if hovered {
        pal.tok.hover
    } else {
        pal.tile
    };
    let bcol = if checked {
        pal.accent
    } else if hovered {
        pal.tok.border_strong
    } else {
        pal.tile_line
    };
    let bw = if checked { px(2.0).max(2) } else { px(1.0).max(1) };
    if folder_id == "esports" {
        fill_round_rect(surf, r, 0.0, bg, Some((bcol, bw as f32)), clip);
    } else {
        draw_modern_card(surf, r, Some(bg), Some((bcol, bw)), pal, s, clip);
    }

    let fx = r.x as f32 + pxf(10.0);
    let fw = pxf(26.0);
    let fh = pxf(22.0);
    let fy = r.y as f32 + (r.h as f32 - fh) * 0.5;
    if folder_id == "esports" {
        let cut = pxf(4.0);
        let tab = [
            (fx + cut, fy),
            (fx + fw * 0.44, fy),
            (fx + fw * 0.56, fy + pxf(4.0)),
            (fx + fw, fy + pxf(4.0)),
            (fx + fw, fy + pxf(8.0)),
            (fx, fy + pxf(8.0)),
            (fx, fy + cut),
        ];
        fill_polygon(surf, &tab, pal.accent, clip);
        let body = [
            (fx, fy + pxf(6.0)),
            (fx + fw, fy + pxf(6.0)),
            (fx + fw, fy + fh - cut),
            (fx + fw - cut, fy + fh),
            (fx, fy + fh),
        ];
        fill_polygon(surf, &body, hex_rgb("#1a1e28"), clip);
        stroke_polygon(surf, &body, pxf(1.0).max(1.0), hex_rgb("#4c566a"), clip);
        draw_line(
            surf,
            fx + pxf(3.0),
            fy + pxf(9.0),
            fx + fw - pxf(3.0),
            fy + pxf(9.0),
            pxf(1.5).max(1.0),
            pal.accent,
            clip,
        );
    } else {
        let tab = [
            (fx, fy + pxf(2.0)),
            (fx + pxf(2.0), fy),
            (fx + fw * 0.42, fy),
            (fx + fw * 0.56, fy + pxf(4.0)),
            (fx + fw - pxf(1.0), fy + pxf(4.0)),
            (fx + fw, fy + pxf(6.0)),
            (fx + fw, fy + pxf(9.0)),
            (fx, fy + pxf(9.0)),
        ];
        fill_polygon(surf, &tab, hex_rgb("#e3940f"), clip);
        let body = Rect::new(
            fx.round() as i32,
            (fy + pxf(6.0)).round() as i32,
            fw.round() as i32,
            (fh - pxf(6.0)).round() as i32,
        );
        fill_round_rect(
            surf,
            body,
            pxf(3.0),
            hex_rgb("#fdd868"),
            Some((hex_rgb("#d48b0c"), pxf(1.0).max(1.0))),
            clip,
        );
    }

    let role = if checked {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let (_, _, lh) = text.line_metrics(11.0, s, role);
    let ty = r.y + (r.h - lh) / 2;
    let col = if checked { pal.heading } else { pal.text };
    draw_text_clipped(surf, text, title, r.x + px(42.0), ty, 11.0, s, role, col, clip);
}

/// Draw `WallpaperCard` (`122×80` logical px) with real decoded thumbnail.
#[allow(clippy::too_many_arguments)]
pub fn draw_wallpaper_card(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    wp_cache: &mut WallpaperCache,
    r: Rect,
    wp_path: &str,
    title: &str,
    checked: bool,
    hovered: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let px = |v: f32| (v * s).round() as i32;
    let pxf = |v: f32| v * s;
    let bg = if checked {
        pal.tok.accent_soft
    } else if hovered {
        pal.tok.hover
    } else {
        pal.panel
    };
    let bcol = if checked {
        pal.accent
    } else if hovered {
        pal.tok.border_strong
    } else {
        pal.panel_line
    };
    let bw = if checked { px(2.0).max(2) } else { px(1.0).max(1) };
    draw_modern_card(surf, r, Some(bg), Some((bcol, bw)), pal, s, clip);

    let tr = Rect::new(r.x + px(5.0), r.y + px(5.0), r.w - px(10.0), px(48.0));
    if let Some(img) = wp_cache.get_cached(wp_path, 260) {
        blit_image_cover(surf, img, tr, pxf(5.0), None, clip);
    } else {
        fill_round_rect(surf, tr, pxf(5.0), pal.stage, None, clip);
    }

    let role = if checked {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let elided = text.elide_right(title, r.w - px(8.0), 9.0, s, role);
    let tw = text.measure_width(&elided, 9.0, s, role);
    let (_, _, lh) = text.line_metrics(9.0, s, role);
    let tx = r.x + (r.w - tw) / 2;
    let ty = r.y + px(56.0) + (px(20.0) - lh) / 2;
    let col = if checked { pal.heading } else { pal.text_dim };
    draw_text_clipped(surf, text, &elided, tx, ty, 9.0, s, role, col, clip);
}

/// Draw `Swatch` (`28×28` logical px circular accent colour button).
#[allow(clippy::too_many_arguments)]
pub fn draw_swatch(
    surf: &mut ShmSurface,
    r: Rect,
    color_hex: &str,
    checked: bool,
    hovered: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let pxf = |v: f32| v * s;
    let cx = r.x as f32 + r.w as f32 * 0.5;
    let cy = r.y as f32 + r.h as f32 * 0.5;
    let outer_r = (r.w.min(r.h) as f32) * 0.5 - pxf(1.5);
    let inner_r = (outer_r - pxf(2.5)).max(2.0);
    let col = hex_rgb(color_hex);
    fill_circle(surf, cx, cy, inner_r, col, clip);
    if checked || hovered {
        let ring_col = if checked { pal.text } else { pal.text_dim };
        stroke_circle(surf, cx, cy, outer_r, pxf(1.8).max(1.2), ring_col, clip);
    }
    if checked {
        let lw = pxf(2.0).max(1.5);
        draw_line(
            surf,
            cx - pxf(4.5),
            cy + pxf(0.2),
            cx - pxf(1.5),
            cy + pxf(3.2),
            lw,
            (255, 255, 255),
            clip,
        );
        draw_line(
            surf,
            cx - pxf(1.5),
            cy + pxf(3.2),
            cx + pxf(4.8),
            cy - pxf(3.5),
            lw,
            (255, 255, 255),
            clip,
        );
    }
}

/// Draw a standard NFUA OS checkbox with crisp checkmark.
#[allow(clippy::too_many_arguments)]
pub fn draw_checkbox(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    checked: bool,
    enabled: bool,
    hovered: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let px = |v: f32| (v * s).round() as i32;
    let pxf = |v: f32| v * s;
    let box_sz = px(15.0);
    let by = r.y + (r.h - box_sz) / 2;
    let br = Rect::new(r.x, by, box_sz, box_sz);
    let fill = if checked && enabled {
        pal.accent
    } else if checked {
        pal.pill_border
    } else {
        pal.field
    };
    let bcol = if !enabled {
        pal.panel_line
    } else if checked {
        pal.accent
    } else if hovered {
        pal.accent
    } else {
        pal.field_border
    };
    fill_round_rect(surf, br, pxf(4.0), fill, Some((bcol, pxf(1.0).max(1.0))), clip);
    if checked {
        let chk = if enabled { pal.accent_fg } else { pal.text_dim };
        let lw = pxf(1.8).max(1.2);
        let cx = br.x as f32 + box_sz as f32 * 0.5;
        let cy = br.y as f32 + box_sz as f32 * 0.5;
        draw_line(
            surf,
            cx - pxf(4.0),
            cy + pxf(0.3),
            cx - pxf(1.2),
            cy + pxf(3.2),
            lw,
            chk,
            clip,
        );
        draw_line(
            surf,
            cx - pxf(1.2),
            cy + pxf(3.2),
            cx + pxf(4.2),
            cy - pxf(3.0),
            lw,
            chk,
            clip,
        );
    }
    let col = if enabled { pal.text } else { pal.text_disabled };
    let (_, _, lh) = text.line_metrics(12.0, s, FontRole::UiRegular);
    let ty = r.y + (r.h - lh) / 2;
    let max_tw = (r.w - box_sz - px(8.0)).max(20);
    let elided = text.elide_right(label, max_tw, 12.0, s, FontRole::UiRegular);
    draw_text_clipped(
        surf,
        text,
        &elided,
        r.x + box_sz + px(8.0),
        ty,
        12.0,
        s,
        FontRole::UiRegular,
        col,
        clip,
    );
}
