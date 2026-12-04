//! Official NFUA OS Unified Modern Design System (**C6 — Titanium Neon**, Code C Shapes).
//!
//! Single source of truth for colors, radii, spacing, and anti-aliased `ShmSurface`
//! drawing primitives shared across all modernized NFUA OS apps and shell menus
//! (Calculator, Studio, Backup, Personalization, Sound, Services, Task Scheduler,
//! Disk Management, Store, Sharing, Computer Management, Search, Action Center,
//! Flyouts, Context Menus).
//!
//! Iron Rule #1: Any NFUA 3x3 square-grid logo MUST ALWAYS use strict 90-degree sharp
//! corners (`rx = 0`), regardless of `UiStyle::Modern`.

use crate::config;
use crate::shm_surface::ShmSurface;
use crate::theme::{self, ThemeMode, ThemeTarget};
use serde_json::Value;

/// Built-in high-contrast dark palettes for NFUA OS Modern Design Code (Code C Shapes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModernPaletteId {
    TitaniumNeon,    // C6 (Official Default)
    OledObsidian,    // C1
    MidnightCobalt,  // C2
    CarbonPitch,     // C3
    VelvetAbyss,     // C4
    HighSepGraphite, // C5
}

impl ModernPaletteId {
    pub const ALL: [Self; 6] = [
        Self::TitaniumNeon,
        Self::OledObsidian,
        Self::MidnightCobalt,
        Self::CarbonPitch,
        Self::VelvetAbyss,
        Self::HighSepGraphite,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::TitaniumNeon => "titanium_neon",
            Self::OledObsidian => "oled_obsidian",
            Self::MidnightCobalt => "midnight_cobalt",
            Self::CarbonPitch => "carbon_pitch",
            Self::VelvetAbyss => "velvet_abyss",
            Self::HighSepGraphite => "high_sep_graphite",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::TitaniumNeon => "Titanium Neon",
            Self::OledObsidian => "OLED Obsidian",
            Self::MidnightCobalt => "Midnight Cobalt",
            Self::CarbonPitch => "Carbon Pitch",
            Self::VelvetAbyss => "Velvet Abyss",
            Self::HighSepGraphite => "High-Sep Graphite",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "titanium_neon" | "c6" | "titanium" => Some(Self::TitaniumNeon),
            "oled_obsidian" | "c1" | "obsidian" => Some(Self::OledObsidian),
            "midnight_cobalt" | "c2" | "cobalt" => Some(Self::MidnightCobalt),
            "carbon_pitch" | "c3" | "carbon" => Some(Self::CarbonPitch),
            "velvet_abyss" | "c4" | "velvet" => Some(Self::VelvetAbyss),
            "high_sep_graphite" | "c5" | "graphite" => Some(Self::HighSepGraphite),
            _ => None,
        }
    }
}

/// Read the active `modern_palette` id from `theme.json` (default: `TitaniumNeon`).
pub fn current_palette_id() -> ModernPaletteId {
    let map = config::read(&theme::theme_file());
    map.get("modern_palette")
        .and_then(Value::as_str)
        .and_then(ModernPaletteId::from_str_opt)
        .unwrap_or(ModernPaletteId::TitaniumNeon)
}

/// Read custom per-slot `#rrggbb` color overrides (`modern_colors`) from `theme.json`.
pub fn current_custom_colors() -> serde_json::Map<String, Value> {
    let map = config::read(&theme::theme_file());
    map.get("modern_colors")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// Unified design tokens for **Code C — Soft Fluent**.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModernTokens {
    pub is_light: bool,
    // Surface ladder
    pub canvas: (u8, u8, u8),
    pub sidebar: (u8, u8, u8),
    pub card: (u8, u8, u8),
    pub card2: (u8, u8, u8),
    pub hover: (u8, u8, u8),
    pub border: (u8, u8, u8),
    pub border_strong: (u8, u8, u8),
    // Ink
    pub text: (u8, u8, u8),
    pub muted: (u8, u8, u8),
    // Keypad / segmented tile surfaces
    pub key_num: (u8, u8, u8),
    pub key_op: (u8, u8, u8),
    // Accent (auto-lifted for dark legibility) & semantics
    pub accent: (u8, u8, u8),
    pub accent_ink: (u8, u8, u8),
    pub accent_soft: (u8, u8, u8),
    pub success: (u8, u8, u8),
    pub warning: (u8, u8, u8),
    pub danger: (u8, u8, u8),
    // Radii in logical px (Code C — Soft Fluent)
    pub r_window: i32,
    pub r_card: i32,
    pub r_input: i32,
    pub r_tile: i32,
    pub r_pill: i32,
    pub accent_bar_w: i32,
}

fn ensure_accent_on_surfaces(
    raw_acc: (u8, u8, u8),
    card: (u8, u8, u8),
    canvas: (u8, u8, u8),
    min_ratio: f64,
) -> (u8, u8, u8) {
    let mut acc = theme::ensure_visible_on_bg(raw_acc, card, min_ratio);
    if theme::contrast_ratio_rgb(acc, canvas) < min_ratio {
        acc = theme::ensure_visible_on_bg(acc, canvas, min_ratio);
    }
    if theme::contrast_ratio_rgb(acc, card) < min_ratio {
        let w_min = theme::contrast_ratio_rgb((255, 255, 255), card)
            .min(theme::contrast_ratio_rgb((255, 255, 255), canvas));
        let k_min = theme::contrast_ratio_rgb((0, 0, 0), card)
            .min(theme::contrast_ratio_rgb((0, 0, 0), canvas));
        acc = if w_min >= k_min {
            (255, 255, 255)
        } else {
            (0, 0, 0)
        };
    }
    acc
}

impl ModernTokens {
    /// Build tokens for a specific `ModernPaletteId`, light/dark mode, and `#rrggbb` accent
    /// (without reading `theme.json` custom overrides — ideal for Studio live previews & tests).
    pub fn for_palette(palette: ModernPaletteId, is_light: bool, accent_hex: &str) -> Self {
        let raw_acc = theme::hex_to_rgb(accent_hex).unwrap_or((56, 152, 255));

        if is_light {
            let canvas = (0xf5, 0xf6, 0xf9); // #f5f6f9
            let card = (0xff, 0xff, 0xff); // #ffffff
            let accent = ensure_accent_on_surfaces(raw_acc, card, canvas, 3.5);
            let accent_ink = theme::contrast_ink(accent);
            Self {
                is_light: true,
                canvas,
                sidebar: (0xef, 0xf1, 0xf6),       // #eff1f6
                card,
                card2: (0xf4, 0xf6, 0xfa),         // #f4f6fa
                hover: (0xeb, 0xef, 0xf5),         // #ebeff5
                border: (0xdf, 0xe3, 0xec),        // #dfe3ec
                border_strong: (0xc3, 0xca, 0xd8), // #c3cad8
                text: (0x17, 0x19, 0x23),          // #171923
                muted: (0x60, 0x67, 0x7a),         // #60677a
                key_num: (0xff, 0xff, 0xff),       // #ffffff
                key_op: (0xf1, 0xf3, 0xf8),        // #f1f3f8
                accent,
                accent_ink,
                accent_soft: mix_rgb(card, accent, 0.14),
                success: (22, 163, 74),
                warning: (217, 119, 6),
                danger: (220, 38, 38),
                r_window: 14,
                r_card: 12,
                r_input: 10,
                r_tile: 10,
                r_pill: 999,
                accent_bar_w: 4,
            }
        } else {
            let (canvas, sidebar, card, card2, hover, border, border_strong, text, muted, key_num, key_op) =
                match palette {
                    ModernPaletteId::TitaniumNeon => (
                        (0x06, 0x07, 0x09), (0x0c, 0x0e, 0x13), (0x12, 0x15, 0x1c), (0x1b, 0x20, 0x2b),
                        (0x24, 0x2b, 0x3a), (0x2c, 0x34, 0x45), (0x4a, 0x57, 0x72),
                        (0xff, 0xff, 0xff), (0x8f, 0x9b, 0xb0), (0x19, 0x1e, 0x28), (0x10, 0x13, 0x1a),
                    ),
                    ModernPaletteId::OledObsidian => (
                        (0x0b, 0x0c, 0x0f), (0x10, 0x12, 0x17), (0x15, 0x18, 0x1f), (0x1d, 0x21, 0x2b),
                        (0x25, 0x2a, 0x36), (0x27, 0x2c, 0x38), (0x3e, 0x46, 0x58),
                        (0xff, 0xff, 0xff), (0x8e, 0x96, 0xa8), (0x1c, 0x20, 0x2a), (0x13, 0x16, 0x1e),
                    ),
                    ModernPaletteId::MidnightCobalt => (
                        (0x08, 0x0b, 0x12), (0x0d, 0x12, 0x1d), (0x12, 0x18, 0x26), (0x1a, 0x22, 0x35),
                        (0x23, 0x2e, 0x46), (0x24, 0x30, 0x4a), (0x3b, 0x4e, 0x74),
                        (0xf8, 0xfa, 0xff), (0x88, 0x99, 0xb8), (0x19, 0x21, 0x33), (0x10, 0x16, 0x24),
                    ),
                    ModernPaletteId::CarbonPitch => (
                        (0x0a, 0x0a, 0x0c), (0x11, 0x11, 0x14), (0x17, 0x17, 0x1b), (0x20, 0x20, 0x26),
                        (0x2a, 0x2a, 0x32), (0x2b, 0x2b, 0x34), (0x44, 0x44, 0x52),
                        (0xff, 0xff, 0xff), (0x94, 0x94, 0xa3), (0x1f, 0x1f, 0x25), (0x15, 0x15, 0x19),
                    ),
                    ModernPaletteId::VelvetAbyss => (
                        (0x0c, 0x0a, 0x12), (0x12, 0x10, 0x1c), (0x18, 0x15, 0x25), (0x22, 0x1e, 0x33),
                        (0x2c, 0x27, 0x42), (0x2d, 0x28, 0x44), (0x49, 0x41, 0x6b),
                        (0xfb, 0xfa, 0xff), (0x98, 0x90, 0xb3), (0x20, 0x1c, 0x30), (0x15, 0x12, 0x21),
                    ),
                    ModernPaletteId::HighSepGraphite => (
                        (0x10, 0x12, 0x16), (0x15, 0x18, 0x1e), (0x1c, 0x20, 0x28), (0x25, 0x2b, 0x36),
                        (0x2f, 0x37, 0x45), (0x31, 0x39, 0x48), (0x4b, 0x57, 0x6d),
                        (0xff, 0xff, 0xff), (0x99, 0xa3, 0xb8), (0x24, 0x29, 0x34), (0x18, 0x1c, 0x24),
                    ),
                };
            let accent = ensure_accent_on_surfaces(raw_acc, card, canvas, 3.5);
            let accent_ink = theme::contrast_ink(accent);
            Self {
                is_light: false,
                canvas,
                sidebar,
                card,
                card2,
                hover,
                border,
                border_strong,
                text,
                muted,
                key_num,
                key_op,
                accent,
                accent_ink,
                accent_soft: mix_rgb(card, accent, 0.24),
                success: (34, 197, 94),
                warning: (245, 158, 11),
                danger: (239, 68, 68),
                r_window: 14,
                r_card: 12,
                r_input: 10,
                r_tile: 10,
                r_pill: 999,
                accent_bar_w: 4,
            }
        }
    }

    /// Apply optional per-slot `#rrggbb` overrides (`modern_colors` map in `theme.json`).
    pub fn apply_overrides(&mut self, overrides: &serde_json::Map<String, Value>) {
        let get = |k: &str| overrides.get(k).and_then(Value::as_str).and_then(theme::hex_to_rgb);
        if !self.is_light {
            if let Some(c) = get("canvas") { self.canvas = c; }
            if let Some(c) = get("sidebar") { self.sidebar = c; }
            if let Some(c) = get("card") { self.card = c; }
            if let Some(c) = get("card2") { self.card2 = c; }
            if let Some(c) = get("hover") { self.hover = c; }
            if let Some(c) = get("border") { self.border = c; }
            if let Some(c) = get("border_strong") { self.border_strong = c; }
            if let Some(c) = get("text") { self.text = c; }
            if let Some(c) = get("muted") { self.muted = c; }
            if let Some(c) = get("key_num") { self.key_num = c; }
            if let Some(c) = get("key_op") { self.key_op = c; }
        }
        if let Some(c) = get("success") { self.success = c; }
        if let Some(c) = get("warning") { self.warning = c; }
        if let Some(c) = get("danger") { self.danger = c; }
        self.accent = ensure_accent_on_surfaces(self.accent, self.card, self.canvas, 3.5);
        self.accent_ink = theme::contrast_ink(self.accent);
        self.accent_soft = mix_rgb(self.card, self.accent, if self.is_light { 0.14 } else { 0.24 });
        self.text = theme::ensure_visible_on_bg(self.text, self.card, 4.5);
    }

    /// Build tokens for an explicit light/dark flag and `#rrggbb` accent, automatically
    /// honouring the user's chosen `modern_palette` & `modern_colors` in `theme.json`.
    pub fn from_mode_accent(is_light: bool, accent_hex: &str) -> Self {
        let mut tok = Self::for_palette(current_palette_id(), is_light, accent_hex);
        let overrides = current_custom_colors();
        if !overrides.is_empty() {
            tok.apply_overrides(&overrides);
        }
        tok
    }

    /// Build Code C tokens from the current live `theme.json` for `target` (`Apps` or `Shell`).
    pub fn current(target: ThemeTarget) -> Self {
        let snap = theme::current_theme();
        Self::from_mode_accent(snap.mode(target) == ThemeMode::Light, &snap.accent)
    }

    /// Scale a logical radius cleanly to physical pixels, clamped to half the rect's short side.
    pub fn radius_px(r_lpx: i32, w: i32, h: i32, scale: f32) -> i32 {
        let max_r = (w.min(h) / 2).max(0);
        if r_lpx >= 900 {
            max_r
        } else {
            (((r_lpx as f32) * scale).round() as i32).clamp(0, max_r)
        }
    }
}

/// Linearly blend two RGB triples (`t` in `0.0..=1.0`).
#[inline]
pub fn mix_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 {
        ((x as f32) * (1.0 - t) + (y as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

#[inline]
fn blend_px(buf: &mut [u8], idx: usize, col: (u8, u8, u8), alpha: f32) {
    if alpha <= 0.001 {
        return;
    }
    if alpha >= 0.999 {
        buf[idx] = col.2;
        buf[idx + 1] = col.1;
        buf[idx + 2] = col.0;
        buf[idx + 3] = 255;
        return;
    }
    let inv = 1.0 - alpha;
    buf[idx] = ((buf[idx] as f32) * inv + (col.2 as f32) * alpha)
        .round()
        .clamp(0.0, 255.0) as u8;
    buf[idx + 1] = ((buf[idx + 1] as f32) * inv + (col.1 as f32) * alpha)
        .round()
        .clamp(0.0, 255.0) as u8;
    buf[idx + 2] = ((buf[idx + 2] as f32) * inv + (col.0 as f32) * alpha)
        .round()
        .clamp(0.0, 255.0) as u8;
    buf[idx + 3] = 255;
}

/// Anti-aliased filled rounded rectangle on `ShmSurface`.
pub fn fill_rounded_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    col: (u8, u8, u8),
) {
    fill_rounded_rect_alpha(surf, x, y, w, h, radius, col, 1.0);
}

/// Fill (or alpha-blend) the horizontal pixel span `[xa, xb)` of one row with `col`.
#[inline]
fn fill_span(buf: &mut [u8], row_off: usize, xa: i32, xb: i32, col: (u8, u8, u8), alpha: f32) {
    if xa >= xb || alpha <= 0.001 {
        return;
    }
    let start = row_off + (xa as usize) * 4;
    let end = row_off + (xb as usize) * 4;
    if alpha >= 0.999 {
        let px = [col.2, col.1, col.0, 255];
        for chunk in buf[start..end].chunks_exact_mut(4) {
            chunk.copy_from_slice(&px);
        }
    } else {
        let mut i = start;
        while i < end {
            blend_px(buf, i, col, alpha);
            i += 4;
        }
    }
}

/// Anti-aliased filled rounded rectangle with alpha blending (`0.0..=1.0`).
///
/// Only the four `r × r` corner quadrants evaluate the per-pixel distance field; the
/// straight bands (every row between the corners, and the middle span of corner rows)
/// are written with flat span fills. Output is bit-identical to the full per-pixel SDF.
#[allow(clippy::too_many_arguments)]
pub fn fill_rounded_rect_alpha(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    col: (u8, u8, u8),
    alpha: f32,
) {
    if w <= 0 || h <= 0 || alpha <= 0.001 {
        return;
    }
    let r = radius.clamp(0, (w.min(h) / 2).max(0));
    if r == 0 && alpha >= 0.999 {
        surf.fill_rect(x, y, w, h, col);
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(sw);
    let y1 = (y + h).min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let rf = r as f32;
    let cx_l = x as f32 + rf;
    let cx_r = (x + w) as f32 - rf;
    let cy_t = y as f32 + rf;
    let cy_b = (y + h) as f32 - rf;
    // Corner columns: `px + 0.5 < x + r` (left) and `px + 0.5 > x + w - r` (right).
    let mid_a = (x + r).clamp(x0, x1);
    let mid_b = (x + w - r).clamp(mid_a, x1);

    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        let dy = if fy < cy_t {
            cy_t - fy
        } else if fy > cy_b {
            fy - cy_b
        } else {
            0.0
        };
        let row_off = (py as usize) * (sw as usize) * 4;
        if dy == 0.0 {
            fill_span(buf, row_off, x0, x1, col, alpha);
            continue;
        }
        let corner_px = |buf: &mut [u8], px: i32| {
            let fx = px as f32 + 0.5;
            let dx = if fx < cx_l { cx_l - fx } else { fx - cx_r };
            let d = (dx * dx + dy * dy).sqrt();
            let cov = (rf + 0.5 - d).clamp(0.0, 1.0);
            if cov > 0.001 {
                blend_px(buf, row_off + (px as usize) * 4, col, cov * alpha);
            }
        };
        for px in x0..mid_a {
            corner_px(buf, px);
        }
        fill_span(buf, row_off, mid_a, mid_b, col, alpha);
        for px in mid_b..x1 {
            corner_px(buf, px);
        }
    }
}

/// Anti-aliased stroked rounded rectangle border on `ShmSurface`.
///
/// Skips the untouched interior entirely: corner rows evaluate the SDF only in the corner
/// quadrants (the middle span has a row-constant coverage), straight rows only within
/// `max(r, thickness + 1)` px of the left / right edges. Bit-identical to the full SDF loop.
#[allow(clippy::too_many_arguments)]
pub fn stroke_rounded_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    thickness: i32,
    col: (u8, u8, u8),
) {
    if w <= 0 || h <= 0 || thickness <= 0 {
        return;
    }
    let r = radius.clamp(0, (w.min(h) / 2).max(0));
    if r == 0 {
        surf.stroke_rect(x, y, w, h, thickness, col);
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(sw);
    let y1 = (y + h).min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let t = thickness as f32;
    let rf = r as f32;
    let cx = x as f32 + (w as f32) * 0.5;
    let cy = y as f32 + (h as f32) * 0.5;
    let hx = (w as f32) * 0.5 - rf;
    let hy = (h as f32) * 0.5 - rf;
    // Band width: beyond it (and outside the corner quadrants) coverage is provably zero.
    let band = r.max(thickness + 1);
    let corner_a = (x + r).clamp(x0, x1);
    let corner_b = (x + w - r).clamp(corner_a, x1);
    let band_a = (x + band).clamp(x0, x1);
    let band_b = (x + w - band).clamp(band_a, x1);
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let fy = (py as f32 + 0.5 - cy).abs();
        let qy = (fy - hy).max(0.0);
        let row_off = (py as usize) * (sw as usize) * 4;
        let sdf_px = |buf: &mut [u8], px: i32| {
            let fx = (px as f32 + 0.5 - cx).abs();
            let qx = (fx - hx).max(0.0);
            let sd = (qx * qx + qy * qy).sqrt() + (fx - hx).max(fy - hy).min(0.0) - rf;
            // Inside outer edge (sd <= 0) and outside inner edge (sd >= -t)
            let outer = (0.5 - sd).clamp(0.0, 1.0);
            let inner = (sd + t + 0.5).clamp(0.0, 1.0);
            let cov = outer.min(inner);
            if cov > 0.001 {
                blend_px(buf, row_off + (px as usize) * 4, col, cov);
            }
        };
        if qy > 0.0 {
            // Corner row: middle span (qx == 0) has sd = qy - r, constant along the row.
            for px in x0..corner_a {
                sdf_px(buf, px);
            }
            let sd = qy - rf;
            let cov = (0.5 - sd).clamp(0.0, 1.0).min((sd + t + 0.5).clamp(0.0, 1.0));
            if cov > 0.001 {
                let mut i = row_off + (corner_a as usize) * 4;
                let end = row_off + (corner_b as usize) * 4;
                while i < end {
                    blend_px(buf, i, col, cov);
                    i += 4;
                }
            }
            for px in corner_b..x1 {
                sdf_px(buf, px);
            }
        } else if py < y + band || py >= y + h - band {
            // Rows close to the top / bottom edge (thick strokes on small radii).
            for px in x0..x1 {
                sdf_px(buf, px);
            }
        } else {
            for px in x0..band_a {
                sdf_px(buf, px);
            }
            for px in band_b..x1 {
                sdf_px(buf, px);
            }
        }
    }
}

/// Draw a Code C — Soft Fluent elevated card with subtle top specular hairline.
#[allow(clippy::too_many_arguments)]
pub fn draw_card(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: f32,
    tok: &ModernTokens,
) {
    let r = ModernTokens::radius_px(tok.r_card, w, h, scale);
    let bw = (1.0 * scale).round().max(1.0) as i32;
    fill_rounded_rect(surf, x, y, w, h, r, tok.card);
    stroke_rounded_rect(surf, x, y, w, h, r, bw, tok.border);
    // Crisp 1px top specular highlight inside dark C6 Titanium Neon cards
    if !tok.is_light && w > r * 2 + 4 {
        let spec = mix_rgb(tok.card, (255, 255, 255), 0.12);
        surf.fill_rect(x + r, y + bw, w - r * 2, bw, spec);
    }
}

/// Draw a Code C — Soft Fluent full-pill toggle switch.
pub fn draw_toggle_switch(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    on: bool,
    tok: &ModernTokens,
) {
    let r = h / 2;
    let track = if on { tok.accent } else { tok.border_strong };
    fill_rounded_rect(surf, x, y, w, h, r, track);
    let pad = (h / 8).max(2);
    let knob = (h - pad * 2).max(4);
    let kx = if on { x + w - pad - knob } else { x + pad };
    let knob_col = if on {
        tok.accent_ink
    } else {
        toggle_off_knob(tok)
    };
    fill_rounded_rect(surf, kx, y + pad, knob, knob, knob / 2, knob_col);
}

/// Off-state toggle knob colour: crisp neutral grey (`muted`, lifted to >= 3:1 against the
/// off-track) in Light theme instead of harsh pure black; high-contrast ink in Dark theme.
pub fn toggle_off_knob(tok: &ModernTokens) -> (u8, u8, u8) {
    if tok.is_light {
        theme::ensure_visible_on_bg(tok.muted, tok.border_strong, 3.0)
    } else {
        theme::contrast_ink(tok.border_strong)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_modern_tokens_code_c_soft_fluent() {
        let dark = ModernTokens::from_mode_accent(false, "#3898ff");
        assert_eq!(dark.canvas, (0x06, 0x07, 0x09));
        assert_eq!(dark.card, (0x12, 0x15, 0x1c));
        assert_eq!(dark.border_strong, (0x4a, 0x57, 0x72));
        assert_eq!(dark.r_window, 14);
        assert_eq!(dark.r_card, 12);
        assert_eq!(dark.r_input, 10);
        assert_eq!(dark.r_pill, 999);

        // Near-black accent auto-lifts on dark surfaces
        let lifted = ModernTokens::from_mode_accent(false, "#0a0a0a");
        assert_eq!(lifted.accent, (76, 194, 255));

        let light = ModernTokens::from_mode_accent(true, "#0078d7");
        assert_eq!(light.canvas, (0xf5, 0xf6, 0xf9));
        assert_eq!(light.card, (0xff, 0xff, 0xff));

        // Accent must meet >= 3.5:1 against BOTH card and canvas across extreme accents
        for is_light in [false, true] {
            for hex in ["#000000", "#ffffff", "#00b7c3", "#ffd700", "#0078d7"] {
                let tok = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, is_light, hex);
                assert!(
                    theme::contrast_ratio_rgb(tok.accent, tok.card) >= 3.5,
                    "accent {hex} (light={is_light}) failed card contrast"
                );
                assert!(
                    theme::contrast_ratio_rgb(tok.accent, tok.canvas) >= 3.5,
                    "accent {hex} (light={is_light}) failed canvas contrast"
                );
                assert_eq!(tok.accent_ink, theme::contrast_ink(tok.accent));
            }
        }

        // Toggle switch active knob must use accent_ink (dark on bright teal/yellow)
        let teal_tok = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#00b7c3");
        assert_eq!(teal_tok.accent_ink, (16, 16, 16));
        let mut surf = ShmSurface::new_offscreen(60, 30);
        surf.clear(teal_tok.card);
        draw_toggle_switch(&mut surf, 4, 4, 44, 22, true, &teal_tok);
        let kx = (4 + 44 - 2 - 18 + 9) as usize;
        let ky = (4 + 2 + 9) as usize;
        let idx = (ky * surf.width() as usize + kx) * 4;
        let buf = surf.pixels();
        assert_eq!((buf[idx + 2], buf[idx + 1], buf[idx]), teal_tok.accent_ink);
    }

    #[test]
    fn test_radius_px_and_mix_rgb() {
        assert_eq!(ModernTokens::radius_px(999, 100, 32, 2.0), 16);
        assert_eq!(ModernTokens::radius_px(12, 200, 100, 2.0), 24);
        assert_eq!(mix_rgb((0, 0, 0), (100, 200, 50), 0.5), (50, 100, 25));
    }

    #[test]
    fn test_stroke_rounded_rect_all_four_edges_card_and_pill() {
        let bg = (0x06, 0x07, 0x09);
        let border = (0x38, 0x98, 0xff);
        let px_rgb = |surf: &ShmSurface, x: usize, y: usize| -> (u8, u8, u8, u8) {
            let idx = (y * surf.width() as usize + x) * 4;
            let buf = surf.pixels();
            (buf[idx + 2], buf[idx + 1], buf[idx], buf[idx + 3])
        };

        for (label, radius) in [("card (r=12)", 12), ("full pill (r=30)", 30)] {
            for thickness in [1, 2] {
                let mut surf = ShmSurface::new_offscreen(200, 60);
                surf.clear(bg);
                stroke_rounded_rect(&mut surf, 0, 0, 200, 60, radius, thickness, border);

                let checks = [
                    ("top-center", 100usize, 0usize),
                    ("bottom-center", 100, 59),
                    ("left-center", 0, 30),
                    ("right-center", 199, 30),
                ];
                for (edge, x, y) in checks {
                    let (r, g, b, a) = px_rgb(&surf, x, y);
                    assert_eq!(a, 255, "{label} t={thickness} {edge} ({x},{y}) alpha must be opaque");
                    assert!(
                        r.abs_diff(border.0) <= 2
                            && g.abs_diff(border.1) <= 2
                            && b.abs_diff(border.2) <= 2,
                        "{label} t={thickness} {edge} ({x},{y}) expected border {border:?}, got ({r},{g},{b})"
                    );
                }

                // Interior center must remain untouched background
                let (cr, cg, cb, ca) = px_rgb(&surf, 100, 30);
                assert_eq!(
                    (cr, cg, cb, ca),
                    (bg.0, bg.1, bg.2, 255),
                    "{label} t={thickness} interior center must remain background"
                );
            }
        }
    }

    // ---- Reference (pre-optimisation) full-rect per-pixel SDF implementations ----
    #[allow(clippy::too_many_arguments)]
    fn ref_fill(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, radius: i32, col: (u8, u8, u8), alpha: f32) {
        if w <= 0 || h <= 0 || alpha <= 0.001 {
            return;
        }
        let r = radius.clamp(0, (w.min(h) / 2).max(0));
        if r == 0 && alpha >= 0.999 {
            surf.fill_rect(x, y, w, h, col);
            return;
        }
        let sw = surf.width() as i32;
        let sh = surf.height() as i32;
        let (x0, y0, x1, y1) = (x.max(0), y.max(0), (x + w).min(sw), (y + h).min(sh));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let rf = r as f32;
        let (cx_l, cx_r) = (x as f32 + rf, (x + w) as f32 - rf);
        let (cy_t, cy_b) = (y as f32 + rf, (y + h) as f32 - rf);
        let buf = surf.pixels_mut();
        for py in y0..y1 {
            let fy = py as f32 + 0.5;
            let dy = if fy < cy_t { cy_t - fy } else if fy > cy_b { fy - cy_b } else { 0.0 };
            let row_off = (py as usize) * (sw as usize) * 4;
            for px in x0..x1 {
                let fx = px as f32 + 0.5;
                let dx = if fx < cx_l { cx_l - fx } else if fx > cx_r { fx - cx_r } else { 0.0 };
                let cov = if dx == 0.0 || dy == 0.0 {
                    1.0
                } else {
                    let d = (dx * dx + dy * dy).sqrt();
                    (rf + 0.5 - d).clamp(0.0, 1.0)
                };
                if cov > 0.001 {
                    blend_px(buf, row_off + (px as usize) * 4, col, cov * alpha);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn ref_stroke(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, radius: i32, thickness: i32, col: (u8, u8, u8)) {
        if w <= 0 || h <= 0 || thickness <= 0 {
            return;
        }
        let r = radius.clamp(0, (w.min(h) / 2).max(0));
        if r == 0 {
            surf.stroke_rect(x, y, w, h, thickness, col);
            return;
        }
        let sw = surf.width() as i32;
        let sh = surf.height() as i32;
        let (x0, y0, x1, y1) = (x.max(0), y.max(0), (x + w).min(sw), (y + h).min(sh));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let t = thickness as f32;
        let rf = r as f32;
        let cx = x as f32 + (w as f32) * 0.5;
        let cy = y as f32 + (h as f32) * 0.5;
        let hx = (w as f32) * 0.5 - rf;
        let hy = (h as f32) * 0.5 - rf;
        let buf = surf.pixels_mut();
        for py in y0..y1 {
            let fy = (py as f32 + 0.5 - cy).abs();
            let qy = (fy - hy).max(0.0);
            let row_off = (py as usize) * (sw as usize) * 4;
            for px in x0..x1 {
                let fx = (px as f32 + 0.5 - cx).abs();
                let qx = (fx - hx).max(0.0);
                let sd = (qx * qx + qy * qy).sqrt() + (fx - hx).max(fy - hy).min(0.0) - rf;
                let cov = (0.5 - sd).clamp(0.0, 1.0).min((sd + t + 0.5).clamp(0.0, 1.0));
                if cov > 0.001 {
                    blend_px(buf, row_off + (px as usize) * 4, col, cov);
                }
            }
        }
    }

    fn rect_cases() -> Vec<(i32, i32, i32, i32, i32)> {
        // (x, y, w, h, r) incl. r=0, w<2r, h<2r, odd sizes, partial / full clipping
        vec![
            (4, 4, 80, 40, 12),
            (3, 5, 81, 39, 24),
            (0, 0, 120, 70, 0),
            (10, 10, 20, 60, 30),
            (10, 10, 60, 15, 30),
            (7, 9, 1, 1, 5),
            (7, 9, 2, 3, 1),
            (-15, -9, 70, 50, 14),
            (90, 50, 60, 40, 999),
            (20, 20, 33, 33, 16),
            (200, 200, 10, 10, 3),
        ]
    }

    fn noisy_surface() -> ShmSurface {
        let mut s = ShmSurface::new_offscreen(130, 80);
        let buf = s.pixels_mut();
        for (i, b) in buf.iter_mut().enumerate() {
            *b = if i % 4 == 3 { 255 } else { (i * 37 % 251) as u8 };
        }
        s
    }

    #[test]
    fn test_fast_fill_rounded_rect_matches_reference_bit_for_bit() {
        let col = (0x38, 0x98, 0xff);
        for (x, y, w, h, r) in rect_cases() {
            for alpha in [1.0f32, 0.999_5, 0.6, 0.25, 0.0005] {
                let mut fast = noisy_surface();
                let mut reference = noisy_surface();
                fill_rounded_rect_alpha(&mut fast, x, y, w, h, r, col, alpha);
                ref_fill(&mut reference, x, y, w, h, r, col, alpha);
                assert!(
                    fast.pixels() == reference.pixels(),
                    "fill mismatch for rect ({x},{y},{w},{h}) r={r} alpha={alpha}"
                );
            }
        }
    }

    #[test]
    fn test_fast_stroke_rounded_rect_matches_reference_bit_for_bit() {
        let col = (0xc3, 0xca, 0xd8);
        for (x, y, w, h, r) in rect_cases() {
            for t in [1, 2, 3, 7, 40] {
                let mut fast = noisy_surface();
                let mut reference = noisy_surface();
                stroke_rounded_rect(&mut fast, x, y, w, h, r, t, col);
                ref_stroke(&mut reference, x, y, w, h, r, t, col);
                assert!(
                    fast.pixels() == reference.pixels(),
                    "stroke mismatch for rect ({x},{y},{w},{h}) r={r} t={t}"
                );
            }
        }
    }

    #[test]
    fn test_fill_rounded_rect_corner_and_interior_pixels() {
        let bg = (0, 0, 0);
        let col = (200, 100, 50);
        let px = |s: &ShmSurface, x: usize, y: usize| {
            let i = (y * s.width() as usize + x) * 4;
            let b = s.pixels();
            (b[i + 2], b[i + 1], b[i])
        };
        let mut s = ShmSurface::new_offscreen(100, 60);
        s.clear(bg);
        fill_rounded_rect(&mut s, 10, 10, 80, 40, 12, col);
        assert_eq!(px(&s, 50, 30), col, "interior solid");
        assert_eq!(px(&s, 50, 10), col, "top edge middle solid");
        assert_eq!(px(&s, 10, 30), col, "left edge middle solid");
        assert_eq!(px(&s, 10, 10), bg, "outer corner pixel stays background");
        assert_eq!(px(&s, 89, 49), bg, "bottom-right corner pixel stays background");
        let (r, _, _) = px(&s, 13, 13);
        assert!(r > 0 && r <= 200, "corner arc pixel is anti-aliased / covered");

        // Half-transparent interior blends 50/50
        let mut s2 = ShmSurface::new_offscreen(100, 60);
        s2.clear(bg);
        fill_rounded_rect_alpha(&mut s2, 10, 10, 80, 40, 12, col, 0.5);
        assert_eq!(px(&s2, 50, 30), (100, 50, 25));
    }

    #[test]
    fn test_toggle_off_knob_light_and_dark() {
        for is_light in [true, false] {
            let tok = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, is_light, "#0078d7");
            let knob = toggle_off_knob(&tok);
            let ratio = theme::contrast_ratio_rgb(knob, tok.border_strong);
            assert!(ratio >= 3.0, "light={is_light}: off knob vs track contrast {ratio:.2} < 3");
            if is_light {
                assert_ne!(knob, (0, 0, 0));
                assert_ne!(knob, (16, 16, 16), "light off knob must not be harsh black ink");
                assert_ne!(knob, tok.accent_ink, "off knob distinguishable from on knob");
                let lum = |c: (u8, u8, u8)| c.0 as u32 + c.1 as u32 + c.2 as u32;
                assert!(lum(knob) > 3 * 48, "light off knob is a neutral grey, not black");
            } else {
                assert_eq!(knob, (255, 255, 255));
            }

            // Rendered knob center uses that colour on the off-track
            let mut surf = ShmSurface::new_offscreen(60, 30);
            surf.clear(tok.card);
            draw_toggle_switch(&mut surf, 4, 4, 44, 22, false, &tok);
            let (kx, ky) = ((4 + 2 + 9) as usize, (4 + 2 + 9) as usize);
            let idx = (ky * surf.width() as usize + kx) * 4;
            let b = surf.pixels();
            assert_eq!((b[idx + 2], b[idx + 1], b[idx]), knob);
            // Track pixel between knob and right end is the off-track colour
            let tx = (4 + 44 - 8) as usize;
            let tidx = (ky * surf.width() as usize + tx) * 4;
            assert_eq!((b[tidx + 2], b[tidx + 1], b[tidx]), tok.border_strong);
        }
    }
}
