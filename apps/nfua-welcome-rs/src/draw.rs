//! Crisp 2D rendering primitives, official NFUA OS **C6 — Titanium Neon** palette & Code C
//! plush shapes (`nfua_common_rs::modern_ui`), wallpaper cover-scaler, and Welcome visual
//! cards (`UiStyleCard`, `StyleCard`, `ModeTile`, `FolderStyleTile`, `WallpaperCard`,
//! `Swatch`, `ToggleRow`, Step hero icons) on `nfua_common_rs::shm_surface::ShmSurface`.

use nfua_common_rs::icon_loader::{self, IconPixmap};
use nfua_common_rs::modern_ui::{
    draw_card, draw_toggle_switch, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::shm_surface::{ShmSurface, NFUA_LOGO_BLUE, NFUA_LOGO_YELLOW};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme;
use nfua_common_rs::themes_gallery::{ThemePreset, WallpaperPresetHint};
use serde_json::{Map, Value};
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

/// Apply `modern_colors` overrides for BOTH dark and light presets with polarity checks,
/// secondary-slot auto-derivation, and WCAG contrast enforcement.
pub fn apply_modern_color_overrides(tok: &mut ModernTokens, overrides: &Map<String, Value>) {
    tok.apply_overrides(overrides);
}

impl Palette {
    pub fn from_tokens(tok: ModernTokens) -> Self {
        let accent = tok.accent;
        let accent_fg = tok.accent_ink;
        if tok.is_light {
            let banner = mix_rgb(tok.card, tok.warning, 0.16);
            let banner_text = theme::ensure_visible_on_bg((110, 62, 4), banner, 4.5);
            let link = theme::ensure_visible_on_bg(accent, tok.card, 4.5);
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
                banner,
                banner_text,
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
                link,
                accent,
                accent_hover: mix_rgb(accent, (0, 0, 0), 0.10),
                accent_fg,
                scrim: (tok.canvas.0, tok.canvas.1, tok.canvas.2, 198),
            }
        } else {
            // Official C6 — Titanium Neon (Code C plush shapes + high-contrast jet-black armor)
            let banner = mix_rgb(tok.card, tok.warning, 0.24);
            let banner_text =
                theme::ensure_visible_on_bg(mix_rgb(tok.warning, (255, 255, 255), 0.55), banner, 4.5);
            let link = theme::ensure_visible_on_bg(mix_rgb(accent, (255, 255, 255), 0.22), tok.card, 4.5);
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
                banner,
                banner_text,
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
                link,
                accent,
                accent_hover: mix_rgb(accent, (255, 255, 255), 0.14),
                accent_fg,
                scrim: (tok.canvas.0, tok.canvas.1, tok.canvas.2, 188),
            }
        }
    }

    pub fn for_mode(light: bool, accent_override: Option<&str>) -> Self {
        let th = theme::current_theme();
        let accent_hex = accent_override
            .and_then(theme::parse_hex)
            .unwrap_or_else(|| th.accent.clone());
        let pal_id = nfua_common_rs::modern_ui::current_palette_id();
        let mut tok = ModernTokens::for_palette(pal_id, light, &accent_hex);
        let overrides = nfua_common_rs::modern_ui::current_custom_colors();
        apply_modern_color_overrides(&mut tok, &overrides);
        Self::from_tokens(tok)
    }

    /// Build a full Welcome palette for a curated [`ThemePreset`], applying all Cozy Warm /
    /// Pastel / Dark `modern_colors` surface overrides immediately (including light surfaces!).
    pub fn for_preset(preset: &ThemePreset, accent_override: Option<&str>) -> Self {
        let accent_hex = accent_override
            .and_then(theme::parse_hex)
            .unwrap_or_else(|| preset.accent_hex.to_string());
        let mut tok = ModernTokens::for_palette(
            preset.modern_palette_id(),
            !preset.dark_mode,
            &accent_hex,
        );
        let overrides = preset.modern_colors_map();
        apply_modern_color_overrides(&mut tok, &overrides);
        if !preset.rounded_corners {
            tok.r_window = 0;
            tok.r_card = 2;
            tok.r_input = 2;
            tok.r_tile = 2;
            tok.r_pill = 2;
        }
        Self::from_tokens(tok)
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

/// Draw a Code C (`12 lpx`) elevated card.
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
    } else {
        fill_round_rect(surf, r, rad as f32, bg, Some((bcol, bw as f32)), clip);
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
    (qx.max(0.0).hypot(qy.max(0.0))) + qx.max(qy).min(0.0) - r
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
    p0: (f32, f32),
    p1: (f32, f32),
    thickness: f32,
    color: Rgb,
    clip: Option<Rect>,
) {
    let (x0, y0) = p0;
    let (x1, y1) = p1;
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
        draw_line(surf, (x0, y0), (x1, y1), thickness, color, clip);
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
    /// Decode a wallpaper / preview image and shrink it to fit `max_side × max_side`.
    ///
    /// Raster formats (JPEG, PNG, WebP, BMP, GIF) go through the `image` crate, sniffing the
    /// content first so a mislabelled extension still decodes; SVG goes through the shared icon
    /// loader. Returns `None` for unreadable or fully transparent files.
    pub fn decode_file(path: &str, max_side: u32) -> Option<Self> {
        let p = Path::new(path);
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "svg" || ext == "svgz" {
            let pm = icon_loader::decode_icon_file(p, max_side)?;
            return Self::from_icon_pixmap(pm);
        }
        let bytes = std::fs::read(p).ok()?;
        Self::decode_bytes(&bytes, max_side)
    }

    /// Decode raster image bytes (format sniffed from the content).
    pub fn decode_bytes(bytes: &[u8], max_side: u32) -> Option<Self> {
        let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .ok()?;
        let img = reader.decode().ok()?;
        let side = max_side.max(1);
        let img = if img.width() > side || img.height() > side {
            img.thumbnail(side, side)
        } else {
            img
        };
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        Self::from_icon_pixmap(IconPixmap {
            w,
            h,
            rgba: rgba.into_raw(),
        })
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

/// Longest side of a decoded wallpaper thumbnail.
pub const THUMB_SIDE: u32 = 260;

/// Cache of decoded wallpapers (JPEG / PNG / WebP / SVG) for backdrop and thumbnail previews.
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
                        (cx + rad * t0.cos(), cy + rad * t0.sin()),
                        (cx + rad * t1.cos(), cy + rad * t1.sin()),
                        lw,
                        color,
                        None,
                    );
                }
            }
        }
        "system" => {
            // Monitor outline + stand, with a small power symbol on the screen
            let x0 = r.x as f32 + px(4.0);
            let y0 = r.y as f32 + px(6.0);
            let x1 = r.x as f32 + px(36.0);
            let y1 = r.y as f32 + px(28.0);
            draw_line(surf, (x0, y0), (x1, y0), lw, color, None);
            draw_line(surf, (x0, y1), (x1, y1), lw, color, None);
            draw_line(surf, (x0, y0), (x0, y1), lw, color, None);
            draw_line(surf, (x1, y0), (x1, y1), lw, color, None);
            let cx = r.x as f32 + px(20.0);
            draw_line(surf, (cx, y1), (cx, r.y as f32 + px(34.0)), lw, color, None);
            draw_line(surf, (cx - px(7.0), r.y as f32 + px(34.0)), (cx + px(7.0), r.y as f32 + px(34.0)), lw, color, None);
            let pcy = (y0 + y1) * 0.5 + px(1.0);
            stroke_circle(surf, cx, pcy, px(5.5), lw * 0.85, color, None);
            draw_line(surf, (cx, pcy - px(8.0)), (cx, pcy - px(1.5)), lw * 0.85, color, None);
        }
        "look" => {
            // Paint brush silhouette (matching shot_py_look_dark.png)
            let bx = r.x as f32 + px(8.0);
            let by = r.y as f32 + px(4.0);
            let bw = px(24.0);
            let bh = px(18.0);
            // Brush head box
            draw_line(surf, (bx, by), (bx + bw, by), lw, color, None);
            draw_line(surf, (bx, by), (bx, by + bh), lw, color, None);
            draw_line(surf, (bx + bw, by), (bx + bw, by + bh), lw, color, None);
            draw_line(surf, (bx, by + bh * 0.62), (bx + bw, by + bh * 0.62), lw, color, None);
            // Bristle notches
            draw_line(surf, (bx + bw * 0.35, by), (bx + bw * 0.35, by + px(5.0)), lw * 0.85, color, None);
            draw_line(surf, (bx + bw * 0.65, by), (bx + bw * 0.65, by + px(4.0)), lw * 0.85, color, None);
            // Taper to handle
            let hx = bx + bw * 0.5;
            let hy0 = by + bh;
            let hy1 = r.y as f32 + px(35.0);
            let hw = px(4.0);
            draw_line(surf, (bx, hy0), (hx - hw, hy0 + px(4.0)), lw, color, None);
            draw_line(surf, (bx + bw, hy0), (hx + hw, hy0 + px(4.0)), lw, color, None);
            draw_line(surf, (hx - hw, hy0 + px(4.0)), (hx - hw, hy1), lw, color, None);
            draw_line(surf, (hx + hw, hy0 + px(4.0)), (hx + hw, hy1), lw, color, None);
            draw_line(surf, (hx - hw, hy1), (hx + hw, hy1), lw, color, None);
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
            draw_line(surf, (pcx - arm, pcy), (pcx + arm, pcy), lw, color, None);
            draw_line(surf, (pcx, pcy - arm), (pcx, pcy + arm), lw, color, None);
        }
        "done" => {
            let cx = r.x as f32 + r.w as f32 * 0.5;
            let cy = r.y as f32 + r.h as f32 * 0.5;
            stroke_circle(surf, cx, cy, px(16.0), lw, color, None);
            draw_line(
                surf,
                (cx - px(7.0), cy + px(0.5)),
                (cx - px(2.0), cy + px(5.5)),
                lw * 1.1,
                color,
                None,
            );
            draw_line(
                surf,
                (cx - px(2.0), cy + px(5.5)),
                (cx + px(8.0), cy - px(5.5)),
                lw * 1.1,
                color,
                None,
            );
        }
        _ => {}
    }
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
            (fx + pxf(3.0), fy + pxf(9.0)),
            (fx + fw - pxf(3.0), fy + pxf(9.0)),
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
    if let Some(img) = wp_cache.get_cached(wp_path, THUMB_SIDE) {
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
            (cx - pxf(4.5), cy + pxf(0.2)),
            (cx - pxf(1.5), cy + pxf(3.2)),
            lw,
            (255, 255, 255),
            clip,
        );
        draw_line(
            surf,
            (cx - pxf(1.5), cy + pxf(3.2)),
            (cx + pxf(4.8), cy - pxf(3.5)),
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
    } else if checked || hovered {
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
            (cx - pxf(4.0), cy + pxf(0.3)),
            (cx - pxf(1.2), cy + pxf(3.2)),
            lw,
            chk,
            clip,
        );
        draw_line(
            surf,
            (cx - pxf(1.2), cy + pxf(3.2)),
            (cx + pxf(4.2), cy - pxf(3.0)),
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

/// Draw a curated [`ThemePreset`] gallery card with miniature desktop preview (including a strict
/// 90-degree 3x3 NFUA logo), active highlight, category/active state, and 4 palette swatches.
#[allow(clippy::too_many_arguments)]
pub fn draw_theme_preset_card(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    preset: &ThemePreset,
    active: bool,
    hovered: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    if r.w <= 8 || r.h <= 8 {
        return;
    }
    let px = |v: f32| (v * s).round() as i32;
    let pxf = |v: f32| v * s;
    let bg = if active {
        pal.tok.accent_soft
    } else if hovered {
        pal.tok.hover
    } else {
        pal.tile
    };
    let bcol = if active {
        pal.accent
    } else if hovered {
        pal.tok.border_strong
    } else {
        pal.tile_line
    };
    let bw = if active { px(2.0).max(2) } else { px(1.0).max(1) };
    if !preset.rounded_corners {
        fill_round_rect(surf, r, 0.0, bg, Some((bcol, bw as f32)), clip);
    } else {
        draw_modern_card(surf, r, Some(bg), Some((bcol, bw)), pal, s, clip);
    }

    let pad = px(4.0);
    let prev_h = (r.h - px(24.0)).max(px(22.0));
    let pr = Rect::new(r.x + pad, r.y + pad, r.w - pad * 2, prev_h);
    let prev_rad = if preset.rounded_corners { pxf(4.0) } else { 0.0 };
    let sw_bg = preset.preview_swatches[0];
    let sw_surface = preset.preview_swatches[1];
    let sw_card = preset.preview_swatches[2];
    let sw_accent = preset.preview_swatches[3];
    let frame_bg = preset
        .frame_tint_hex
        .and_then(theme::hex_to_rgb)
        .unwrap_or(sw_surface);
    let tb_bg = preset
        .taskbar_tint_hex
        .and_then(theme::hex_to_rgb)
        .unwrap_or_else(|| mix_rgb(sw_surface, (0, 0, 0), if preset.dark_mode { 0.22 } else { 0.06 }));

    // Backdrop inside preview
    fill_round_rect(surf, pr, prev_rad, sw_bg, None, clip);
    match preset.wallpaper_hint {
        WallpaperPresetHint::LiveScene { .. } => {
            let gw = (pr.w - px(8.0)).max(6);
            let gh = (pr.h * 45 / 100).max(5);
            fill_round_rect(
                surf,
                Rect::new(pr.x + px(4.0), pr.y + px(3.0), gw, gh),
                prev_rad * 0.6,
                mix_rgb(sw_bg, sw_accent, 0.42),
                None,
                clip,
            );
        }
        WallpaperPresetHint::StaticAsset(_) => {
            let gw = (pr.w * 60 / 100).max(6);
            let gh = (pr.h * 48 / 100).max(5);
            fill_round_rect(
                surf,
                Rect::new(pr.x + px(3.0), pr.y + px(3.0), gw, gh),
                prev_rad * 0.5,
                mix_rgb(sw_bg, sw_accent, 0.28),
                None,
                clip,
            );
        }
        WallpaperPresetHint::SolidColor(_) => {}
    }

    // Mini window inside preview
    let tb_h = px(10.0).max(8).min(pr.h / 3);
    let tb_y = pr.bottom() - tb_h;
    let win_w = (pr.w * 54 / 100).max(px(26.0));
    let win_h = (pr.h - tb_h - px(6.0)).max(px(9.0));
    let win_r = Rect::new(pr.x + (pr.w - win_w) / 2, pr.y + px(3.0), win_w, win_h);
    let win_rad = if preset.rounded_corners { pxf(2.5) } else { 0.0 };
    fill_round_rect(surf, win_r, win_rad, sw_card, None, clip);
    let tb_bar_h = px(4.0).max(2).min(win_h / 2);
    fill_rect_clipped(
        surf,
        Rect::new(win_r.x, win_r.y, win_r.w, tb_bar_h),
        if preset.accent_on_bars { sw_accent } else { frame_bg },
        clip,
    );
    fill_rect_clipped(
        surf,
        Rect::new(win_r.x + px(4.0), win_r.y + tb_bar_h + px(2.0), (win_r.w - px(10.0)).max(4), px(2.0).max(1)),
        sw_accent,
        clip,
    );

    // Mini bottom taskbar + strict 90-degree sharp 3x3 NFUA Start logo (rx=0 always!)
    fill_rect_clipped(surf, Rect::new(pr.x, tb_y, pr.w, tb_h), tb_bg, clip);
    let sq = px(2.0).max(1);
    let sq_gap = px(1.0).max(1);
    let logo_sz = sq * 3 + sq_gap * 2;
    let lx = pr.x + px(4.0);
    let ly = tb_y + (tb_h - logo_sz) / 2;
    if theme::contrast_ratio_rgb(NFUA_LOGO_BLUE, tb_bg) < 2.1 {
        fill_rect_clipped(
            surf,
            Rect::new(lx - 1, ly - 1, logo_sz + 2, logo_sz + 2),
            (0x0c, 0x10, 0x18),
            clip,
        );
    }
    for row in 0..3 {
        for col_i in 0..3 {
            let c = if row == 1 && col_i == 1 {
                NFUA_LOGO_YELLOW
            } else {
                NFUA_LOGO_BLUE
            };
            fill_rect_clipped(
                surf,
                Rect::new(lx + col_i * (sq + sq_gap), ly + row * (sq + sq_gap), sq, sq),
                c,
                clip,
            );
        }
    }

    // Mini taskbar accent underline indicator
    let ind_x = lx + logo_sz + px(4.0);
    let ind_w = px(8.0).max(4);
    fill_rect_clipped(
        surf,
        Rect::new(ind_x, tb_y + px(2.0), ind_w, (tb_h - px(4.0)).max(2)),
        mix_rgb(tb_bg, preset.text_fg, 0.22),
        clip,
    );
    fill_rect_clipped(
        surf,
        Rect::new(ind_x, tb_y + tb_h - px(2.0).max(1), ind_w, px(1.5).max(1)),
        sw_accent,
        clip,
    );

    // Bottom label row: theme name + 4 tiny color swatches
    let sw_sz = px(5.0).max(4);
    let sw_gap = px(2.0).max(1);
    let swatches_w = 4 * sw_sz + 3 * sw_gap;
    let footer_y = pr.bottom() + px(2.0);
    let footer_h = (r.bottom() - footer_y - px(2.0)).max(10);
    let role = if active { FontRole::UiBold } else { FontRole::UiRegular };
    let (_, _, lh) = text.line_metrics(9.5, s, role);
    let max_tw = (r.w - pad * 2 - swatches_w - px(4.0)).max(24);
    let elided = text.elide_right(preset.name, max_tw, 9.5, s, role);
    let ty = footer_y + (footer_h - lh) / 2;
    let fg = if active { pal.heading } else { pal.text };
    draw_text_clipped(surf, text, &elided, r.x + pad, ty, 9.5, s, role, fg, clip);

    let sx0 = r.right() - pad - swatches_w;
    let sy = footer_y + (footer_h - sw_sz) / 2;
    for (idx, &col) in preset.preview_swatches.iter().enumerate() {
        let sr = Rect::new(sx0 + (idx as i32) * (sw_sz + sw_gap), sy, sw_sz, sw_sz);
        fill_rect_clipped(surf, sr, col, clip);
    }
}

/// Draw a compact 1-click flagship theme chip with 3 swatch dots + label (used on Step 1 Quick Setup).
#[allow(clippy::too_many_arguments)]
pub fn draw_theme_chip(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    preset: &ThemePreset,
    active: bool,
    hovered: bool,
    pal: &Palette,
    s: f32,
    clip: Option<Rect>,
) {
    let px = |v: f32| (v * s).round() as i32;
    let bw = if active { px(1.8).max(2) } else { px(1.0).max(1) };
    let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, s);
    let (bg, fg, bcol, role) = if active {
        (pal.tok.accent_soft, pal.heading, pal.accent, FontRole::UiBold)
    } else if hovered {
        (pal.tok.hover, pal.heading, pal.accent, FontRole::UiRegular)
    } else {
        (pal.pill_bg, pal.text, pal.tok.border_strong, FontRole::UiRegular)
    };
    if is_fully_inside(r, clip) {
        fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bw, bcol);
    } else {
        fill_round_rect(surf, r, rad as f32, bg, Some((bcol, bw as f32)), clip);
    }

    // 3 miniature crisp swatch squares (surface, card, accent)
    let sw = px(6.0).max(4);
    let sg = px(2.0).max(1);
    let sx0 = r.x + px(9.0);
    let sy = r.y + (r.h - sw) / 2;
    for (idx, col) in [preset.surface_bg, preset.card_bg, preset.preview_swatches[3]]
        .iter()
        .enumerate()
    {
        fill_rect_clipped(surf, Rect::new(sx0 + (idx as i32) * (sw + sg), sy, sw, sw), *col, clip);
    }
    let text_x = sx0 + 3 * sw + 2 * sg + px(6.0);
    let max_tw = (r.right() - text_x - px(8.0)).max(12);
    let elided = text.elide_right(preset.name, max_tw, 11.0, s, role);
    let (_, _, lh) = text.line_metrics(11.0, s, role);
    draw_text_clipped(
        surf,
        text,
        &elided,
        text_x,
        r.y + (r.h - lh) / 2,
        11.0,
        s,
        role,
        fg,
        clip,
    );
}

/// Measure width needed for a compact 1-click flagship theme chip.
pub fn measure_theme_chip_width(text: &mut TextEngine, name: &str, s: f32) -> i32 {
    let px = |v: f32| (v * s).round() as i32;
    let sw = px(6.0).max(4);
    let sg = px(2.0).max(1);
    let tw = text.measure_width(name, 11.0, s, FontRole::UiBold);
    px(9.0) + 3 * sw + 2 * sg + px(6.0) + tw + px(10.0)
}

#[inline]
fn fill_scanline(row: &mut [u8], rgb: Rgb) {
    let px = [rgb.2, rgb.1, rgb.0, 255];
    for chunk in row.as_chunks_mut::<4>().0 {
        *chunk = px;
    }
}

/// Fast atmospheric backdrop renderer for live 4K scene previews and solid Cozy Warm presets.
pub fn draw_showcase_backdrop(
    surf: &mut ShmSurface,
    scene_and_color: Option<(&str, &str)>,
    solid_rgb: Option<Rgb>,
    accent: Rgb,
    scrim: (u8, u8, u8, u8),
) {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    if sw <= 0 || sh <= 0 {
        return;
    }

    let (top, bottom, glow_a, glow_b) = match scene_and_color {
        Some(("aurora-silk", color)) => {
            let glow = if color == "borealis" {
                (0x14, 0xf1, 0x95)
            } else {
                accent
            };
            ((0x05, 0x10, 0x1c), (0x08, 0x0b, 0x16), glow, (0x00, 0xb8, 0xd4))
        }
        Some(("twilight-comets", _)) => {
            ((0x08, 0x0d, 0x22), (0x17, 0x12, 0x2b), (0x38, 0xb6, 0xff), (0xf5, 0x9e, 0x0b))
        }
        Some(("midnight-rain", _)) => {
            ((0x06, 0x09, 0x14), (0x0c, 0x10, 0x22), (0x00, 0xd4, 0xff), (0xe1, 0x1d, 0x84))
        }
        Some(("sakura-night", _)) => {
            ((0x13, 0x0c, 0x1d), (0x24, 0x13, 0x29), (0xf4, 0x72, 0xb6), (0xfb, 0xcf, 0xe8))
        }
        Some((_, _)) => ((0x09, 0x0e, 0x18), (0x0e, 0x14, 0x24), accent, (0x38, 0xb6, 0xff)),
        None => {
            let base = solid_rgb.unwrap_or((scrim.0, scrim.1, scrim.2));
            let top = mix_rgb(base, (255, 255, 255), 0.04);
            let bot = mix_rgb(base, (0, 0, 0), 0.05);
            surf.clear(base);
            let buf = surf.pixels_mut();
            for y in 0..sh {
                let t = y as f32 / (sh.max(1) as f32);
                let row_rgb = mix_rgb(top, bot, t);
                let row_off = (y as usize) * (sw as usize) * 4;
                fill_scanline(&mut buf[row_off..row_off + (sw as usize) * 4], row_rgb);
            }
            return;
        }
    };

    // Vertical dusk/night sky gradient with gentle scrim tint
    let buf = surf.pixels_mut();
    let scrim_a = (scrim.3 as f32 / 255.0) * 0.45;
    let scrim_rgb = (scrim.0, scrim.1, scrim.2);
    for y in 0..sh {
        let t = y as f32 / (sh.max(1) as f32);
        let sky = mix_rgb(top, bottom, t);
        // Add horizontal auroral/ambient wave sheen in upper half
        let band = ((1.0 - (t * 2.2 - 0.55).abs()).max(0.0)).powf(2.0) * 0.24;
        let lit = mix_rgb(sky, glow_a, band);
        let final_rgb = mix_rgb(lit, scrim_rgb, scrim_a);
        let row_off = (y as usize) * (sw as usize) * 4;
        fill_scanline(&mut buf[row_off..row_off + (sw as usize) * 4], final_rgb);
    }

    // Soft glowing highlights behind card edges
    let c1 = (sw as f32 * 0.16, sh as f32 * 0.24);
    let c2 = (sw as f32 * 0.84, sh as f32 * 0.72);
    let r1 = (sw.min(sh) as f32 * 0.28).max(40.0);
    for (center, col) in [(c1, glow_a), (c2, glow_b)] {
        let x0 = ((center.0 - r1) as i32).max(0);
        let x1 = ((center.0 + r1) as i32).min(sw);
        let y0 = ((center.1 - r1) as i32).max(0);
        let y1 = ((center.1 + r1) as i32).min(sh);
        for py in y0..y1 {
            let dy = py as f32 - center.1;
            for px_i in x0..x1 {
                let dx = px_i as f32 - center.0;
                let d = (dx * dx + dy * dy).sqrt() / r1;
                if d < 1.0 {
                    let a = ((1.0 - d) * (1.0 - d) * 42.0).round() as u8;
                    blend_pixel(buf, sw, sh, px_i, py, col, a);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::themes_gallery::find_theme;

    #[test]
    fn cozy_warm_and_pastel_presets_override_light_surfaces() {
        let warm = find_theme("warm-cream").unwrap();
        let pal_warm = Palette::for_preset(warm, None);
        assert!(pal_warm.tok.is_light);
        assert_eq!(pal_warm.stage, (0xfa, 0xf5, 0xeb), "Warm Cream canvas");
        assert_eq!(pal_warm.card, (0xff, 0xfd, 0xf8), "Warm Cream card");
        assert_eq!(pal_warm.text, (0x2c, 0x24, 0x1e), "Warm Cream ink");
        assert_ne!(pal_warm.stage, (0xf5, 0xf6, 0xf9), "must not stay generic light");

        let sakura = find_theme("sakura-pastel").unwrap();
        let pal_sakura = Palette::for_preset(sakura, None);
        assert!(pal_sakura.tok.is_light);
        assert_eq!(pal_sakura.stage, (0xfd, 0xf5, 0xf7), "Sakura Pastel canvas");
        assert_eq!(pal_sakura.card, (0xff, 0xff, 0xff), "Sakura Pastel card");

        let midnight = find_theme("midnight-neon").unwrap();
        let pal_mid = Palette::for_preset(midnight, None);
        assert!(!pal_mid.tok.is_light);
        assert_eq!(pal_mid.stage, (0x0a, 0x0b, 0x16));
        assert_eq!(pal_mid.card, (0x13, 0x15, 0x28));

        let stealth = find_theme("esports-stealth").unwrap();
        let pal_st = Palette::for_preset(stealth, None);
        assert_eq!(pal_st.tok.r_window, 0);
        assert_eq!(pal_st.accent, (0xe5, 0x39, 0x35));
    }

    #[test]
    fn preset_card_draws_strict_90deg_3x3_logo() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let preset = find_theme("warm-cream").unwrap();
        let pal = Palette::for_preset(preset, None);
        let mut surf = ShmSurface::new_offscreen(200, 100);
        surf.clear(pal.card);
        let r = Rect::new(10, 10, 160, 62);
        draw_theme_preset_card(&mut surf, &mut text, r, preset, true, false, &pal, 1.0, None);
        // Active card border must paint warm terracotta accent on the top edge
        let pix = surf.pixels();
        let o = (10usize * 200 + 80) * 4;
        let (b, g, red) = (pix[o], pix[o + 1], pix[o + 2]);
        assert!(red > 150 && g < 120 && b < 90, "expected terracotta border, got ({red},{g},{b})");

        // Verify the strict 90° sharp 3x3 NFUA emblem inside the mini taskbar:
        // pad=4, prev_h=38 -> pr=(14,14,152,38), tb_h=10, tb_y=42, sq=2, gap=1 -> lx=18, ly=43.
        let rgb_at = |x: usize, y: usize| -> Rgb {
            let idx = (y * 200 + x) * 4;
            (pix[idx + 2], pix[idx + 1], pix[idx])
        };
        assert_eq!(rgb_at(18, 43), NFUA_LOGO_BLUE, "top-left corner pixel of 3x3 emblem must be strict 90deg blue");
        assert_eq!(rgb_at(25, 43), NFUA_LOGO_BLUE, "top-right corner pixel of 3x3 emblem must be strict 90deg blue");
        assert_eq!(rgb_at(18, 50), NFUA_LOGO_BLUE, "bottom-left corner pixel of 3x3 emblem must be strict 90deg blue");
        assert_eq!(rgb_at(25, 50), NFUA_LOGO_BLUE, "bottom-right corner pixel of 3x3 emblem must be strict 90deg blue");
        assert_eq!(rgb_at(21, 46), NFUA_LOGO_YELLOW, "center cell of 3x3 emblem must be NFUA yellow");
    }
}
