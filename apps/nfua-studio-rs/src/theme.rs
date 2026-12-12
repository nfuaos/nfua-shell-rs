//! Elevated Dark & Light color palettes for NFUA Studio's modern appearance studio.

use nfua_common_rs::modern_ui::{self, ModernPaletteId, ModernTokens};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self as shell_theme, ThemeMode, ThemeTarget, UiStyle};
use serde_json::{Map, Value};

pub type Rgb = (u8, u8, u8);

/// Draw top-left positioned text onto `surf` with automatic baseline ascent alignment.
#[allow(clippy::too_many_arguments)]
pub fn draw_txt(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    top_y: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    col: Rgb,
) {
    let (ascent, _, _) = text.line_metrics(logical_px, scale, role);
    let max_x = surf.width() as i32;
    surf.draw_text(text, x, top_y + ascent, max_x, s, logical_px, scale, role, col);
}

/// Draw top-left positioned text clipped cleanly to `max_x`.
#[allow(clippy::too_many_arguments)]
pub fn draw_txt_clipped(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    top_y: i32,
    max_x: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    col: Rgb,
) {
    let (ascent, _, _) = text.line_metrics(logical_px, scale, role);
    let clip = max_x.min(surf.width() as i32).max(x);
    surf.draw_text(text, x, top_y + ascent, clip, s, logical_px, scale, role, col);
}

pub fn hex(s: &str) -> Rgb {
    shell_theme::hex_to_rgb(s).unwrap_or((0x20, 0x20, 0x20))
}

pub fn rgb_to_hex(c: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", c.0, c.1, c.2)
}

fn mix_rgb_u8(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    (
        (a.0 as f32 * inv + b.0 as f32 * t).round().clamp(0.0, 255.0) as u8,
        (a.1 as f32 * inv + b.1 as f32 * t).round().clamp(0.0, 255.0) as u8,
        (a.2 as f32 * inv + b.2 as f32 * t).round().clamp(0.0, 255.0) as u8,
    )
}

/// Perceived luminance check so dark and Cozy Warm / Pastel light `modern_colors` match mode polarity.
#[inline]
pub fn color_is_light(rgb: Rgb) -> bool {
    (u32::from(rgb.0) * 299 + u32::from(rgb.1) * 587 + u32::from(rgb.2) * 114) >= 128_000
}

/// Apply `modern_colors` overrides for BOTH dark and Cozy Warm / Pastel light themes while
/// checking surface luminance polarity against `tok.is_light` and keeping contrast WCAG-safe.
pub fn apply_modern_color_overrides(tok: &mut ModernTokens, overrides: &Map<String, Value>) {
    if overrides.is_empty() {
        return;
    }
    let get = |k: &str| {
        overrides
            .get(k)
            .and_then(Value::as_str)
            .and_then(shell_theme::hex_to_rgb)
    };
    let override_light = get("canvas")
        .or_else(|| get("card"))
        .map(color_is_light);
    if tok.is_light {
        if override_light == Some(true) {
            if let Some(c) = get("canvas") { tok.canvas = c; }
            if let Some(c) = get("sidebar") { tok.sidebar = c; }
            if let Some(c) = get("card") { tok.card = c; }
            if let Some(c) = get("card2") { tok.card2 = c; }
            if let Some(c) = get("hover") { tok.hover = c; }
            if let Some(c) = get("border") { tok.border = c; }
            if let Some(c) = get("border_strong") { tok.border_strong = c; }
            if let Some(c) = get("text") { tok.text = c; }
            if let Some(c) = get("muted") { tok.muted = c; }
            if let Some(c) = get("key_num") { tok.key_num = c; }
            if let Some(c) = get("key_op") { tok.key_op = c; }
            if let Some(c) = get("success") { tok.success = c; }
            if let Some(c) = get("warning") { tok.warning = c; }
            if let Some(c) = get("danger") { tok.danger = c; }
            tok.accent = shell_theme::ensure_visible_on_bg(tok.accent, tok.card, 3.5);
            if shell_theme::contrast_ratio_rgb(tok.accent, tok.canvas) < 3.5 {
                tok.accent = shell_theme::ensure_visible_on_bg(tok.accent, tok.canvas, 3.5);
            }
            tok.accent_ink = shell_theme::contrast_ink(tok.accent);
            tok.accent_soft = mix_rgb_u8(tok.card, tok.accent, 0.14);
            tok.text = shell_theme::ensure_visible_on_bg(tok.text, tok.card, 4.5);
            tok.muted = shell_theme::ensure_visible_on_bg(tok.muted, tok.card, 4.5);
        }
    } else if override_light != Some(true) {
        tok.apply_overrides(overrides);
        tok.muted = shell_theme::ensure_visible_on_bg(tok.muted, tok.card, 4.5);
    }
}

/// Radius helper honoring `UiStyle::Classic` (sharp 0px chrome) vs `UiStyle::Modern` (rounded chrome).
/// NOTE: Strict NFUA 3×3 Logo Rule #1 grids NEVER use this helper — their 9 squares always stay `rx = 0`.
#[inline]
pub fn ui_radius(style: UiStyle, modern_px: i32, scale: f32) -> i32 {
    if style.is_modern() {
        (modern_px as f32 * scale).round() as i32
    } else {
        0
    }
}

#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct Palette {
    pub is_light: bool,
    pub window: Rgb,
    pub header: Rgb,
    pub panel: Rgb,
    pub panel_elevated: Rgb,
    pub side: Rgb,
    pub tile: Rgb,
    pub tile_hover: Rgb,
    pub tile_sel: Rgb,
    pub tile_sel_border: Rgb,
    pub banner: Rgb,
    pub banner_text: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub text_disabled: Rgb,
    pub text_faint: Rgb,
    pub accent: Rgb,
    pub accent_hover: Rgb,
    pub accent_soft: Rgb,
    pub accent_ink: Rgb,
    pub selected: Rgb,
    pub hover: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_disabled: Rgb,
    pub field: Rgb,
    pub field_text: Rgb,
    pub field_border: Rgb,
    pub field_border_focus: Rgb,
    pub border: Rgb,
    pub line: Rgb,
    pub box_border: Rgb,
    pub box_hover: Rgb,
    pub chip_bg: Rgb,
    pub chip_border: Rgb,
    pub good: Rgb,
    pub good_bg: Rgb,
    pub danger: Rgb,
    pub danger_bg: Rgb,
    pub toast_bg: Rgb,
    pub user: Rgb,
    pub stand_in: Rgb,
    pub third: Rgb,
    pub none: Rgb,
    pub preview_light_bg: Rgb,
    pub preview_light_fg: Rgb,
    pub preview_dark_bg: Rgb,
    pub preview_dark_fg: Rgb,
}

impl Palette {
    pub fn from_modern_tokens(tok: &ModernTokens) -> Self {
        let accent = tok.accent;
        let accent_ink = tok.accent_ink;
        if tok.is_light {
            let accent_hover = mix_rgb_u8(accent, (0x00, 0x00, 0x00), 0.12);
            Self {
                is_light: true,
                window: tok.canvas,
                header: tok.card,
                panel: tok.card,
                panel_elevated: tok.card2,
                side: tok.sidebar,
                tile: tok.card2,
                tile_hover: tok.hover,
                tile_sel: tok.accent_soft,
                tile_sel_border: accent,
                banner: (0xff, 0xf4, 0xd6),
                banner_text: (0x6e, 0x4b, 0x00),
                text: tok.text,
                text_dim: tok.muted,
                text_disabled: mix_rgb_u8(tok.muted, tok.card, 0.45),
                text_faint: mix_rgb_u8(tok.muted, tok.card, 0.32),
                accent,
                accent_hover,
                accent_soft: tok.accent_soft,
                accent_ink,
                selected: tok.accent_soft,
                hover: tok.hover,
                button: tok.card2,
                button_hover: tok.hover,
                button_disabled: tok.sidebar,
                field: mix_rgb_u8(tok.card, (0xff, 0xff, 0xff), 0.55),
                field_text: tok.text,
                field_border: tok.border_strong,
                field_border_focus: accent,
                border: tok.border,
                line: tok.border,
                box_border: tok.border_strong,
                box_hover: tok.text,
                chip_bg: tok.card2,
                chip_border: tok.border,
                good: tok.success,
                good_bg: mix_rgb_u8(tok.card, tok.success, 0.14),
                danger: tok.danger,
                danger_bg: mix_rgb_u8(tok.card, tok.danger, 0.12),
                toast_bg: mix_rgb_u8(tok.card, accent, 0.10),
                user: (0x00, 0x5f, 0xb8),
                stand_in: tok.muted,
                third: tok.warning,
                none: tok.border_strong,
                preview_light_bg: tok.canvas,
                preview_light_fg: tok.text,
                preview_dark_bg: (0x1c, 0x1f, 0x26),
                preview_dark_fg: (0xf2, 0xf4, 0xf8),
            }
        } else {
            let accent_hover = mix_rgb_u8(accent, (0xff, 0xff, 0xff), 0.14);
            Self {
                is_light: false,
                window: tok.canvas,
                header: tok.sidebar,
                panel: tok.card,
                panel_elevated: tok.card2,
                side: tok.sidebar,
                tile: tok.card2,
                tile_hover: tok.hover,
                tile_sel: tok.accent_soft,
                tile_sel_border: accent,
                banner: mix_rgb_u8(tok.card, tok.warning, 0.16),
                banner_text: mix_rgb_u8(tok.warning, (0xff, 0xff, 0xff), 0.45),
                text: tok.text,
                text_dim: tok.muted,
                text_disabled: mix_rgb_u8(tok.muted, tok.card, 0.42),
                text_faint: mix_rgb_u8(tok.muted, tok.card, 0.30),
                accent,
                accent_hover,
                accent_soft: tok.accent_soft,
                accent_ink,
                selected: tok.accent_soft,
                hover: tok.hover,
                button: tok.card2,
                button_hover: tok.hover,
                button_disabled: tok.sidebar,
                field: tok.sidebar,
                field_text: tok.text,
                field_border: tok.border,
                field_border_focus: accent,
                border: tok.border,
                line: tok.border,
                box_border: tok.border_strong,
                box_hover: tok.text,
                chip_bg: tok.card2,
                chip_border: tok.border,
                good: tok.success,
                good_bg: mix_rgb_u8(tok.canvas, tok.success, 0.18),
                danger: tok.danger,
                danger_bg: mix_rgb_u8(tok.canvas, tok.danger, 0.18),
                toast_bg: tok.card2,
                user: (0x4c, 0xc2, 0xff),
                stand_in: tok.muted,
                third: tok.warning,
                none: tok.border_strong,
                preview_light_bg: (0xf0, 0xf2, 0xf6),
                preview_light_fg: (0x16, 0x1a, 0x22),
                preview_dark_bg: tok.canvas,
                preview_dark_fg: tok.text,
            }
        }
    }

    pub fn resolve(
        light: bool,
        palette_id: ModernPaletteId,
        accent_hex: &str,
        overrides: &Map<String, Value>,
    ) -> Self {
        let mut tok = ModernTokens::for_palette(palette_id, light, accent_hex);
        apply_modern_color_overrides(&mut tok, overrides);
        Self::from_modern_tokens(&tok)
    }

    pub fn for_mode(light: bool, accent_hex: &str) -> Self {
        let palette_id = modern_ui::current_palette_id();
        let overrides = modern_ui::current_custom_colors();
        Self::resolve(light, palette_id, accent_hex, &overrides)
    }

    pub fn state_color(&self, state: &str) -> Rgb {
        match state {
            "user" => self.user,
            "assigned" | "current" => self.good,
            "thirdparty" => self.third,
            "fallback" => self.stand_in,
            _ => self.none,
        }
    }
}

pub fn resolve_light(setting: &str) -> bool {
    match setting {
        "light" => true,
        "dark" => false,
        _ => shell_theme::current_theme().mode(ThemeTarget::Apps) == ThemeMode::Light,
    }
}

pub fn hsl_to_hex(h_deg: f32, s_pct: f32, l_pct: f32) -> String {
    let h = ((h_deg % 360.0) + 360.0) % 360.0;
    let s = (s_pct / 100.0).clamp(0.0, 1.0);
    let l = (l_pct / 100.0).clamp(0.0, 1.0);
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = l - c / 2.0;
    let (r1, g1, b1) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    let r = ((r1 + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    let g = ((g1 + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    let b = ((b1 + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    format!("#{r:02x}{g:02x}{b:02x}")
}

pub fn hex_to_hsl(s: &str) -> (f32, f32, f32) {
    let (r8, g8, b8) = hex(s);
    let r = r8 as f32 / 255.0;
    let g = g8 as f32 / 255.0;
    let b = b8 as f32 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let l = (max + min) / 2.0;
    let s_val = if d == 0.0 {
        0.0
    } else {
        d / (1.0 - (2.0 * l - 1.0).abs())
    };
    let h = if d == 0.0 {
        0.0
    } else if (max - r).abs() < 1e-6 {
        60.0 * (((g - b) / d) % 6.0)
    } else if (max - g).abs() < 1e-6 {
        60.0 * (((b - r) / d) + 2.0)
    } else {
        60.0 * (((r - g) / d) + 4.0)
    };
    let h = if h < 0.0 { h + 360.0 } else { h };
    (h.round(), (s_val * 100.0).round(), (l * 100.0).round())
}
