//! 1:1 WCAG contrast-preserving color palette engine for `nfua-taskbar-rs`.
//!
//! Direct port of Python `nfua-taskbar/accent.py`, `style.css`, `style-light.css`,
//! and `taskbar.py` (`COLOR_NAMES` + `accent_palette`):
//! - Base Dark & Light palettes for both Classic and Modern styles.
//! - When `accent = true`, resolves effective accent from `colors.accent` (if set)
//!   else `shell/theme.json` `accent`, then computes WCAG-verified bar background,
//!   translucent overlay hover/press/running/active tiles, crisp active/running
//!   indicator lines, and subtle accent-tinted hairline border.
//! - Applies explicit `colors.*` overrides from `config.json` last so user/Studio
//!   overrides always win over both Dark/Light and Accent defaults.

use std::path::Path;

use nfua_common_rs::config as common_cfg;
use nfua_common_rs::modern_ui::{mix_rgb, ModernPaletteId, ModernTokens};
use nfua_common_rs::theme::{self, ThemeMode, UiStyle};
use serde_json::{Map, Value};

use crate::config::{read_nested, BarStyle};
use crate::glyphs::Rgb;

pub const DEFAULT_ACCENT: Rgb = (0x00, 0x78, 0xd7);

const TEXT_MIN: f64 = 4.5;
const ACTIVE_MIN: f64 = 4.5;
const LINE_MIN: f64 = 3.0;
const EDGE_MIN: f64 = 1.3;
const EDGE_MAX: f64 = 2.2;

const ALPHA_HOVER: f64 = 0.10;
const ALPHA_PRESS: f64 = 0.06;
const ALPHA_RUN_BG: f64 = 0.08;
const ALPHA_RUN_HOVER: f64 = 0.14;
const ALPHA_RUN_PRESS: f64 = 0.05;
const ALPHA_ACTIVE_BG: f64 = 0.16;
const ALPHA_ACTIVE_HOVER: f64 = 0.22;
const ALPHA_ACTIVE_PRESS: f64 = 0.12;
const ALPHA_MODERN_HOVER: f64 = 0.10;
const ALPHA_MODERN_PRESS: f64 = 0.06;
const ALPHA_MODERN_ACTIVE: f64 = 0.08;
const ALPHA_SEARCH_BG: f64 = 0.12;

/// Rounded hover / active tile radius (logical px) of the Modern bar style.
pub const MODERN_TILE_RADIUS_LPX: i32 = 4;
/// Rounded pill radius (logical px) of the Modern bar style under the Titanium Neon UI style.
pub const TITANIUM_TILE_RADIUS_LPX: i32 = 7;

/// The Titanium Neon bar look applies to the Modern bar style while the shell-wide
/// `UiStyle::Modern` is active; the Classic bar style (and `UiStyle::Classic`) stay 1:1.
pub fn uses_titanium(style: BarStyle, ui_style: UiStyle) -> bool {
    style == BarStyle::Modern && ui_style.is_modern()
}

/// Hover / active tile radius in logical px for the given bar look.
pub fn tile_radius_lpx(titanium: bool) -> i32 {
    if titanium {
        TITANIUM_TILE_RADIUS_LPX
    } else {
        MODERN_TILE_RADIUS_LPX
    }
}

/// Optional per-role colour overrides from `config.json` (`colors.*`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskbarColors {
    pub background: Option<Rgb>,
    pub edge: Option<Rgb>,
    pub hover: Option<Rgb>,
    pub pressed: Option<Rgb>,
    pub running: Option<Rgb>,
    pub running_line: Option<Rgb>,
    pub active: Option<Rgb>,
    pub active_line: Option<Rgb>,
    pub text: Option<Rgb>,
    pub accent: Option<Rgb>,
    pub flyout: Option<Rgb>,
}

/// Parse `#rgb` or `#rrggbb` into `Rgb`; returns `None` for `null`, `""`, `"none"`, or invalid text.
pub fn parse_hex_color(s: &str) -> Option<Rgb> {
    let t = s.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("null") || t.eq_ignore_ascii_case("none") {
        return None;
    }
    let hex = t.strip_prefix('#')?;
    if hex.len() == 3 {
        let mut out = [0u8; 3];
        for (i, ch) in hex.chars().enumerate() {
            let d = ch.to_digit(16)? as u8;
            out[i] = d * 17;
        }
        Some((out[0], out[1], out[2]))
    } else if hex.len() == 6 {
        let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
        let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
        Some((r, g, b))
    } else {
        None
    }
}

pub fn rgb_to_hex(c: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", c.0, c.1, c.2)
}

fn color_is_light(rgb: Rgb) -> bool {
    (u32::from(rgb.0) * 299 + u32::from(rgb.1) * 587 + u32::from(rgb.2) * 114) >= 128_000
}

/// Resolve Code C `ModernTokens` honoring BOTH dark and Cozy Warm / Pastel light
/// `modern_colors` overrides while preventing mismatched dark/light overrides from
/// bleeding across modes and keeping default dark/light presets pixel-identical.
pub fn resolve_modern_tokens_with(
    palette: ModernPaletteId,
    is_light: bool,
    accent_hex: &str,
    overrides: &Map<String, Value>,
) -> ModernTokens {
    let mut tok = ModernTokens::for_palette(palette, is_light, accent_hex);
    if overrides.is_empty() {
        return tok;
    }
    let get = |k: &str| {
        overrides
            .get(k)
            .and_then(Value::as_str)
            .and_then(theme::hex_to_rgb)
    };
    let override_light = get("canvas").or_else(|| get("card")).map(color_is_light);
    if is_light {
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
            tok.accent = theme::ensure_visible_on_bg(tok.accent, tok.card, 3.5);
            if theme::contrast_ratio_rgb(tok.accent, tok.canvas) < 3.5 {
                tok.accent = theme::ensure_visible_on_bg(tok.accent, tok.canvas, 3.5);
            }
            tok.accent_ink = theme::contrast_ink(tok.accent);
            tok.accent_soft = mix_rgb(tok.card, tok.accent, 0.14);
            tok.text = theme::ensure_visible_on_bg(tok.text, tok.card, 4.5);
            tok.muted = theme::ensure_visible_on_bg(tok.muted, tok.card, 4.5);
        } else if override_light.is_none() {
            tok.apply_overrides(overrides);
        }
    } else if override_light != Some(true) {
        tok.apply_overrides(overrides);
    }
    tok
}

/// Resolve shell `ModernTokens` from an explicit `shell/theme.json` path.
pub fn resolve_shell_modern_tokens_from(
    theme_path: &Path,
    is_light: bool,
    accent_hex: &str,
) -> ModernTokens {
    let map = common_cfg::read(theme_path);
    let palette = map
        .get("modern_palette")
        .and_then(Value::as_str)
        .and_then(ModernPaletteId::from_str_opt)
        .unwrap_or(ModernPaletteId::TitaniumNeon);
    let overrides = map
        .get("modern_colors")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    resolve_modern_tokens_with(palette, is_light, accent_hex, &overrides)
}

/// Resolve live shell `ModernTokens` from the active `shell/theme.json`.
pub fn resolve_shell_modern_tokens(is_light: bool, accent_hex: &str) -> ModernTokens {
    resolve_shell_modern_tokens_from(&theme::theme_file(), is_light, accent_hex)
}

impl TaskbarColors {
    pub fn from_raw(raw: &Map<String, Value>) -> Self {
        let get = |key: &str| -> Option<Rgb> {
            read_nested(raw, key)
                .and_then(|v| v.as_str())
                .and_then(parse_hex_color)
        };
        Self {
            background: get("colors.background")
                .or_else(|| get("taskbar_bg"))
                .or_else(|| get("taskbar_color")),
            edge: get("colors.edge"),
            hover: get("colors.hover"),
            pressed: get("colors.pressed"),
            running: get("colors.running"),
            running_line: get("colors.running_line"),
            active: get("colors.active"),
            active_line: get("colors.active_line"),
            text: get("colors.text"),
            accent: get("colors.accent"),
            flyout: get("colors.flyout"),
        }
    }
}

fn srgb_channel(v: f64) -> f64 {
    let c = v / 255.0;
    if c <= 0.03928 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn luminance_f(c: (f64, f64, f64)) -> f64 {
    0.2126 * srgb_channel(c.0) + 0.7152 * srgb_channel(c.1) + 0.0722 * srgb_channel(c.2)
}

pub fn contrast_f(a: (f64, f64, f64), b: (f64, f64, f64)) -> f64 {
    let la = luminance_f(a);
    let lb = luminance_f(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

pub fn mix_f(a: (f64, f64, f64), b: (f64, f64, f64), t: f64) -> (f64, f64, f64) {
    (
        a.0 + (b.0 - a.0) * t,
        a.1 + (b.1 - a.1) * t,
        a.2 + (b.2 - a.2) * t,
    )
}

pub fn blend_over(bg: Rgb, fg: Rgb, alpha: f64) -> Rgb {
    let a = alpha.clamp(0.0, 1.0);
    let f = mix_f(
        (bg.0 as f64, bg.1 as f64, bg.2 as f64),
        (fg.0 as f64, fg.1 as f64, fg.2 as f64),
        a,
    );
    to_rgb(f)
}

fn to_rgb(c: (f64, f64, f64)) -> Rgb {
    (
        c.0.round().clamp(0.0, 255.0) as u8,
        c.1.round().clamp(0.0, 255.0) as u8,
        c.2.round().clamp(0.0, 255.0) as u8,
    )
}

/// Exact port of Python `accent.palette(accent, light)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccentPalette {
    pub accent: Rgb,
    pub light: bool,
    pub bar: Rgb,
    pub ink: Rgb,
    pub overlay: Rgb,
    pub active_line: Rgb,
    pub running_line: Rgb,
    pub edge: Rgb,
}

pub fn compute_accent_palette(accent: Rgb, light: bool) -> AccentPalette {
    let white = (255.0, 255.0, 255.0);
    let black = (0.0, 0.0, 0.0);
    let acc = (accent.0 as f64, accent.1 as f64, accent.2 as f64);
    let ink = if light { black } else { white };
    let away = if light { white } else { black };
    let mut bar = mix_f(acc, away, if light { 0.62 } else { 0.5 });

    let all_alphas = [
        0.0,
        ALPHA_HOVER,
        ALPHA_PRESS,
        ALPHA_RUN_BG,
        ALPHA_RUN_HOVER,
        ALPHA_RUN_PRESS,
        ALPHA_ACTIVE_BG,
        ALPHA_ACTIVE_HOVER,
        ALPHA_ACTIVE_PRESS,
        ALPHA_MODERN_HOVER,
        ALPHA_MODERN_PRESS,
        ALPHA_MODERN_ACTIVE,
        ALPHA_SEARCH_BG,
    ];
    let state_alphas = [
        0.0,
        ALPHA_HOVER,
        ALPHA_PRESS,
        ALPHA_RUN_BG,
        ALPHA_RUN_HOVER,
        ALPHA_RUN_PRESS,
        ALPHA_ACTIVE_BG,
        ALPHA_ACTIVE_HOVER,
        ALPHA_ACTIVE_PRESS,
        ALPHA_MODERN_HOVER,
        ALPHA_MODERN_PRESS,
        ALPHA_MODERN_ACTIVE,
    ];

    let overlay_of = |b: (f64, f64, f64)| -> (f64, f64, f64) {
        if contrast_f(white, b) >= contrast_f(black, b) {
            white
        } else {
            black
        }
    };

    for _ in 0..60 {
        let ov = overlay_of(bar);
        let worst = all_alphas
            .iter()
            .map(|&a| contrast_f(ink, mix_f(bar, ov, a)))
            .fold(f64::INFINITY, f64::min);
        if worst >= TEXT_MIN + 0.05 {
            break;
        }
        bar = mix_f(bar, away, 0.06);
    }

    let ov = overlay_of(bar);
    let states: Vec<(f64, f64, f64)> = state_alphas
        .iter()
        .map(|&a| mix_f(bar, ov, a))
        .collect();
    let worst_line = |c: (f64, f64, f64)| -> f64 {
        states
            .iter()
            .map(|&s| contrast_f(c, s))
            .fold(f64::INFINITY, f64::min)
    };

    let first = |base: (f64, f64, f64),
                 toward: (f64, f64, f64),
                 lo: f64,
                 need: &dyn Fn((f64, f64, f64)) -> bool|
     -> (f64, f64, f64) {
        for i in 0..=40 {
            let t = lo + (1.0 - lo) * (i as f64) / 40.0;
            let c = mix_f(base, toward, t);
            if need(c) {
                return c;
            }
        }
        toward
    };

    let active = first(acc, ov, 0.0, &|c| worst_line(c) >= ACTIVE_MIN + 0.05);
    let running = first(bar, ov, 0.4, &|c| {
        let wl = worst_line(c);
        (wl >= LINE_MIN + 0.05 && contrast_f(c, active) >= 1.15)
            || (wl >= LINE_MIN + 0.05 && (c.0 - ov.0).abs() < 0.01 && (c.1 - ov.1).abs() < 0.01 && (c.2 - ov.2).abs() < 0.01)
    });
    let tint = mix_f(acc, ov, 0.5);
    let mut edge = first(bar, tint, 0.1, &|c| contrast_f(c, bar) >= EDGE_MIN + 0.05);
    if contrast_f(edge, bar) > EDGE_MAX {
        edge = first(bar, ov, 0.05, &|c| contrast_f(c, bar) >= EDGE_MIN + 0.05);
    }

    AccentPalette {
        accent,
        light,
        bar: to_rgb(bar),
        ink: to_rgb(ink),
        overlay: to_rgb(ov),
        active_line: to_rgb(active),
        running_line: to_rgb(running),
        edge: to_rgb(edge),
    }
}

/// Complete resolved taskbar color palette for rendering a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedPalette {
    pub dark: bool,
    pub bar_bg: Rgb,
    pub bar_edge: Rgb,
    pub mid_line: Rgb,
    pub veil: Rgb,
    pub start_ink: Rgb,
    pub glyph_ink: Rgb,
    pub text_col: Rgb,
    pub hover_bg: Rgb,
    pub press_bg: Rgb,
    pub run_bg: Rgb,
    pub run_hover: Rgb,
    pub run_press: Rgb,
    pub run_mark: Rgb,
    pub active_bg: Rgb,
    pub active_hover: Rgb,
    pub active_press: Rgb,
    pub active_line: Rgb,
    pub alert_bg: Rgb,
    pub alert_line: Rgb,
    pub wall_amber: Rgb,
    pub search_bg: Rgb,
    pub search_border: Rgb,
    pub search_text: Rgb,
    pub flyout_bg: Option<Rgb>,
    pub effective_accent: Rgb,
    pub accent_bar_active: bool,
}

impl ResolvedPalette {
    /// Resolve all bar colors from `theme.json` + `config.json` matching Python 1:1.
    #[cfg(test)]
    pub fn resolve(
        mode: ThemeMode,
        style: BarStyle,
        accent_on: bool,
        shell_accent: Rgb,
        theme_custom_bg: Option<Rgb>,
        cfg_colors: &TaskbarColors,
    ) -> Self {
        Self::resolve_styled(mode, style, accent_on, shell_accent, theme_custom_bg, cfg_colors, None)
    }

    /// Like [`resolve`](Self::resolve), plus the Titanium Neon surface when `titanium` carries
    /// the shell's Modern design tokens (Modern bar style + `UiStyle::Modern`, see [`uses_titanium`]).
    /// Accent tint, `theme.json` custom background and `config.json` overrides still win.
    pub fn resolve_styled(
        mode: ThemeMode,
        style: BarStyle,
        accent_on: bool,
        shell_accent: Rgb,
        theme_custom_bg: Option<Rgb>,
        cfg_colors: &TaskbarColors,
        titanium: Option<&ModernTokens>,
    ) -> Self {
        let dark = mode == ThemeMode::Dark;
        let modern = style == BarStyle::Modern;
        let titanium = titanium.filter(|_| modern);

        // 1. Base Dark / Light sheet values (style.css & style-light.css)
        let mut p = Self {
            dark,
            bar_bg: match (modern, dark) {
                (false, true) => (0x10, 0x10, 0x10),
                (false, false) => (0xee, 0xee, 0xee),
                (true, true) => (0x1c, 0x1c, 0x1c),
                (true, false) => (0xee, 0xee, 0xee),
            },
            bar_edge: match (modern, dark) {
                (false, true) => (0x4c, 0x4e, 0x51),
                (false, false) => (0xd0, 0xd0, 0xd0),
                (true, true) => (0x2e, 0x2e, 0x2e),
                (true, false) => (0xd9, 0xd9, 0xd9),
            },
            mid_line: if dark {
                (0x8a, 0x8a, 0x8a)
            } else {
                (0x6e, 0x6e, 0x6e)
            },
            veil: if dark { (0xff, 0xff, 0xff) } else { (0x00, 0x00, 0x00) },
            start_ink: if dark {
                (0xfc, 0xfc, 0xfc)
            } else {
                (0x00, 0x00, 0x00)
            },
            glyph_ink: if dark {
                (0xfc, 0xfc, 0xfc)
            } else {
                (0x00, 0x00, 0x00)
            },
            text_col: if dark {
                (0xff, 0xff, 0xff)
            } else {
                (0x00, 0x00, 0x00)
            },
            hover_bg: match (modern, dark) {
                (false, true) => (0x26, 0x26, 0x26),
                (false, false) => (0xe0, 0xe0, 0xe0),
                (true, true) => (0x2d, 0x2d, 0x2d),
                (true, false) => (0xe0, 0xe0, 0xe0),
            },
            press_bg: match (modern, dark) {
                (false, true) => (0x1c, 0x1c, 0x1c),
                (false, false) => (0xb2, 0xb2, 0xb2),
                (true, true) => (0x26, 0x26, 0x26),
                (true, false) => (0xe6, 0xe6, 0xe6),
            },
            run_bg: if dark {
                (0x33, 0x33, 0x33)
            } else {
                (0xec, 0xec, 0xec)
            },
            run_hover: if dark {
                (0x3d, 0x3d, 0x3d)
            } else {
                (0xff, 0xff, 0xff)
            },
            run_press: if dark {
                (0x2b, 0x2b, 0x2b)
            } else {
                (0xd6, 0xd6, 0xd6)
            },
            run_mark: match (modern, dark) {
                (false, true) => (0xc8, 0xc0, 0xbe),
                (false, false) => (0x3c, 0x3c, 0x3c),
                (true, true) => (0x9d, 0x9d, 0x9d),
                (true, false) => (0x76, 0x76, 0x76),
            },
            active_bg: match (modern, dark) {
                (false, true) => (0x24, 0x57, 0x72),
                (false, false) => (0x9f, 0xcd, 0xf0),
                (true, true) => (0x2a, 0x2a, 0x2a),
                (true, false) => (0xe3, 0xe3, 0xe3),
            },
            active_hover: match (modern, dark) {
                (false, true) => (0x2a, 0x64, 0x85),
                (false, false) => (0xbc, 0xdc, 0xf5),
                (true, true) => (0x2d, 0x2d, 0x2d),
                (true, false) => (0xe0, 0xe0, 0xe0),
            },
            active_press: match (modern, dark) {
                (false, true) => (0x1f, 0x4c, 0x64),
                (false, false) => (0x84, 0xbf, 0xec),
                (true, true) => (0x26, 0x26, 0x26),
                (true, false) => (0xe6, 0xe6, 0xe6),
            },
            active_line: match (modern, dark) {
                (false, true) => (0x39, 0x9e, 0xd3),
                (false, false) => (0x00, 0x5a, 0x9e),
                (true, true) => (0x4c, 0xc2, 0xff),
                (true, false) => (0x00, 0x5f, 0xb8),
            },
            alert_bg: if dark {
                (0x9c, 0x4a, 0x10)
            } else {
                (0xf5, 0xa4, 0x5b)
            },
            alert_line: if dark {
                (0xf0, 0x8a, 0x3c)
            } else {
                (0x8f, 0x3a, 0x00)
            },
            wall_amber: if dark {
                (0xf5, 0x9e, 0x0b)
            } else {
                (0xb4, 0x53, 0x09)
            },
            search_bg: if dark {
                (0x3c, 0x3c, 0x3c)
            } else {
                (0xff, 0xff, 0xff)
            },
            search_border: if dark {
                (0x58, 0x58, 0x58)
            } else {
                (0xc8, 0xc8, 0xc8)
            },
            search_text: if dark {
                (0xd0, 0xd0, 0xd0)
            } else {
                (0x55, 0x55, 0x55)
            },
            flyout_bg: None,
            effective_accent: cfg_colors.accent.unwrap_or(shell_accent),
            accent_bar_active: false,
        };

        // 1b. Titanium Neon surface (same tokens as the Modern Start Menu right above the bar)
        if let Some(tok) = titanium {
            p.apply_titanium(tok);
        }

        // 2. Accent bar tint (Python taskbar.py `accent_palette` + `accent.css_rules`),
        //    on top of the Titanium Neon surface when that look is active.
        if accent_on {
            let acc_src = cfg_colors.accent.unwrap_or(shell_accent);
            let ap = compute_accent_palette(acc_src, !dark);
            p.accent_bar_active = true;
            p.bar_bg = ap.bar;
            p.bar_edge = ap.edge;
            p.veil = ap.overlay;
            p.text_col = ap.ink;
            p.glyph_ink = ap.ink;
            p.start_ink = ap.ink;
            p.hover_bg = blend_over(ap.bar, ap.overlay, if modern { ALPHA_MODERN_HOVER } else { ALPHA_HOVER });
            p.press_bg = blend_over(ap.bar, ap.overlay, if modern { ALPHA_MODERN_PRESS } else { ALPHA_PRESS });
            p.run_bg = blend_over(ap.bar, ap.overlay, ALPHA_RUN_BG);
            p.run_hover = blend_over(ap.bar, ap.overlay, ALPHA_RUN_HOVER);
            p.run_press = blend_over(ap.bar, ap.overlay, ALPHA_RUN_PRESS);
            p.active_bg = blend_over(ap.bar, ap.overlay, if modern { ALPHA_MODERN_ACTIVE } else { ALPHA_ACTIVE_BG });
            p.active_hover = blend_over(ap.bar, ap.overlay, if modern { ALPHA_MODERN_HOVER } else { ALPHA_ACTIVE_HOVER });
            p.active_press = blend_over(ap.bar, ap.overlay, if modern { ALPHA_MODERN_PRESS } else { ALPHA_ACTIVE_PRESS });
            p.run_mark = ap.running_line;
            p.active_line = ap.active_line;
            p.search_bg = blend_over(ap.bar, ap.overlay, ALPHA_SEARCH_BG);
            p.search_border = blend_over(ap.bar, ap.overlay, 0.20);
            p.search_text = blend_over(ap.bar, ap.ink, 0.80);
        } else if let Some(tbg) = theme_custom_bg {
            // Optional theme.json custom taskbar background fallback
            p.bar_bg = tbg;
            let ov = if contrast_f((255.0, 255.0, 255.0), (tbg.0 as f64, tbg.1 as f64, tbg.2 as f64))
                >= contrast_f((0.0, 0.0, 0.0), (tbg.0 as f64, tbg.1 as f64, tbg.2 as f64))
            {
                (255, 255, 255)
            } else {
                (0, 0, 0)
            };
            p.veil = ov;
            p.hover_bg = blend_over(tbg, ov, ALPHA_HOVER);
            p.press_bg = blend_over(tbg, ov, ALPHA_PRESS);
            p.active_bg = blend_over(tbg, ov, if modern { ALPHA_MODERN_ACTIVE } else { ALPHA_ACTIVE_BG });
            p.active_hover = blend_over(tbg, ov, if modern { ALPHA_MODERN_HOVER } else { ALPHA_ACTIVE_HOVER });
        }

        // 3. Explicit config.json `colors.*` overrides ALWAYS win (Python taskbar.py lines 340-343)
        if let Some(c) = cfg_colors.background {
            p.bar_bg = c;
            // Recompute translucent overlays if hover/active weren't explicitly overridden
            let ov = if contrast_f((255.0, 255.0, 255.0), (c.0 as f64, c.1 as f64, c.2 as f64))
                >= contrast_f((0.0, 0.0, 0.0), (c.0 as f64, c.1 as f64, c.2 as f64))
            {
                (255, 255, 255)
            } else {
                (0, 0, 0)
            };
            p.veil = ov;
            if cfg_colors.hover.is_none() {
                p.hover_bg = blend_over(c, ov, ALPHA_HOVER);
                p.run_hover = blend_over(c, ov, ALPHA_RUN_HOVER);
            }
            if cfg_colors.pressed.is_none() {
                p.press_bg = blend_over(c, ov, ALPHA_PRESS);
                p.run_press = blend_over(c, ov, ALPHA_RUN_PRESS);
            }
            if cfg_colors.active.is_none() {
                p.active_bg = blend_over(c, ov, if modern { ALPHA_MODERN_ACTIVE } else { ALPHA_ACTIVE_BG });
                p.active_hover = blend_over(c, ov, if modern { ALPHA_MODERN_HOVER } else { ALPHA_ACTIVE_HOVER });
            }
        }
        if let Some(c) = cfg_colors.edge {
            p.bar_edge = c;
        }
        if let Some(c) = cfg_colors.hover {
            p.hover_bg = c;
            p.run_hover = c;
            p.active_hover = c;
        }
        if let Some(c) = cfg_colors.pressed {
            p.press_bg = c;
            p.run_press = c;
            p.active_press = c;
        }
        if let Some(c) = cfg_colors.running {
            p.run_bg = c;
        }
        if let Some(c) = cfg_colors.running_line {
            p.run_mark = c;
        }
        if let Some(c) = cfg_colors.active {
            p.active_bg = c;
        }
        if let Some(c) = cfg_colors.active_line {
            p.active_line = c;
        }
        if let Some(c) = cfg_colors.text {
            p.text_col = c;
            p.glyph_ink = c;
            p.start_ink = c;
        }
        if let Some(c) = cfg_colors.flyout {
            p.flyout_bg = Some(c);
        }

        p
    }

    /// Titanium Neon slate surface, hairline, ink and rounded-pill fills from `tok`.
    fn apply_titanium(&mut self, tok: &ModernTokens) {
        self.bar_bg = tok.canvas;
        self.bar_edge = if tok.is_light { tok.border_strong } else { tok.border };
        self.mid_line = tok.border_strong;
        self.start_ink = tok.text;
        self.glyph_ink = tok.text;
        self.text_col = tok.text;
        self.hover_bg = tok.hover;
        self.press_bg = mix_rgb(tok.hover, tok.canvas, 0.45);
        self.run_bg = tok.card;
        self.run_hover = tok.hover;
        self.run_press = tok.card2;
        self.run_mark = tok.muted;
        self.active_bg = mix_rgb(tok.card2, tok.accent, 0.14);
        self.active_hover = mix_rgb(tok.hover, tok.accent, 0.18);
        self.active_press = mix_rgb(tok.card2, tok.accent, 0.08);
        self.active_line = tok.accent;
        self.search_bg = tok.card;
        self.search_border = tok.border;
        self.search_text = tok.muted;
    }
}

#[cfg(test)]
mod titanium_tests {
    use super::*;
    use nfua_common_rs::modern_ui::ModernPaletteId;

    fn tok(light: bool) -> ModernTokens {
        ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, light, "#0078d7")
    }

    #[test]
    fn titanium_gate_needs_modern_bar_and_modern_ui_style() {
        assert!(uses_titanium(BarStyle::Modern, UiStyle::Modern));
        assert!(!uses_titanium(BarStyle::Modern, UiStyle::Classic));
        assert!(!uses_titanium(BarStyle::Classic, UiStyle::Modern));
        assert!(!uses_titanium(BarStyle::Classic, UiStyle::Classic));
        assert_eq!(tile_radius_lpx(false), 4);
        let r = tile_radius_lpx(true);
        assert!((6..=8).contains(&r), "Titanium pill radius {r} lpx");
    }

    #[test]
    fn titanium_dark_surface_hairline_and_pills() {
        let t = tok(false);
        let cols = TaskbarColors::default();
        let p = ResolvedPalette::resolve_styled(
            ThemeMode::Dark, BarStyle::Modern, false, DEFAULT_ACCENT, None, &cols, Some(&t),
        );
        // Same slate surface as the Modern Start Menu, never the flat warm-grey #1c1c1c.
        assert_eq!(p.bar_bg, t.canvas);
        assert_ne!(p.bar_bg, (0x1c, 0x1c, 0x1c));
        assert_eq!(p.bar_edge, t.border);
        assert!(p.bar_edge.2 > p.bar_edge.0, "blue-tinted hairline");
        assert_eq!(p.hover_bg, t.hover);
        assert_eq!(p.active_line, t.accent);
        // Active pill brighter than inactive running pill; both visible on the bar.
        assert!(contrast_f(rgbf(p.active_line), rgbf(p.bar_bg)) >= 3.0);
        assert!(contrast_f(rgbf(p.run_mark), rgbf(p.bar_bg)) >= 3.0);
        assert!(contrast_f(rgbf(p.text_col), rgbf(p.bar_bg)) >= 7.0);
        assert_ne!(p.active_bg, p.hover_bg);
    }

    #[test]
    fn titanium_light_frosted_surface() {
        let t = tok(true);
        let p = ResolvedPalette::resolve_styled(
            ThemeMode::Light, BarStyle::Modern, false, DEFAULT_ACCENT, None,
            &TaskbarColors::default(), Some(&t),
        );
        assert_eq!(p.bar_bg, t.canvas);
        assert_eq!(p.bar_edge, t.border_strong);
        assert!(contrast_f(rgbf(p.text_col), rgbf(p.bar_bg)) >= 7.0);
    }

    #[test]
    fn classic_bar_and_classic_ui_style_stay_byte_identical() {
        let t = tok(false);
        let cols = TaskbarColors::default();
        for style in [BarStyle::Classic, BarStyle::Modern] {
            for mode in [ThemeMode::Dark, ThemeMode::Light] {
                for accent in [false, true] {
                    let base = ResolvedPalette::resolve(mode, style, accent, DEFAULT_ACCENT, None, &cols);
                    let none = ResolvedPalette::resolve_styled(
                        mode, style, accent, DEFAULT_ACCENT, None, &cols, None,
                    );
                    assert_eq!(base, none);
                    if style == BarStyle::Classic {
                        // Tokens are ignored for the Classic bar style.
                        let with_tok = ResolvedPalette::resolve_styled(
                            mode, style, accent, DEFAULT_ACCENT, None, &cols, Some(&t),
                        );
                        assert_eq!(base, with_tok);
                    }
                }
            }
        }
        // Classic Modern-bar dark values preserved.
        let m = ResolvedPalette::resolve(ThemeMode::Dark, BarStyle::Modern, false, DEFAULT_ACCENT, None, &cols);
        assert_eq!(m.bar_bg, (0x1c, 0x1c, 0x1c));
        assert_eq!(m.hover_bg, (0x2d, 0x2d, 0x2d));
    }

    #[test]
    fn accent_surfaces_and_user_overrides_still_win_over_titanium() {
        let t = tok(false);
        let acc = ResolvedPalette::resolve_styled(
            ThemeMode::Dark, BarStyle::Modern, true, DEFAULT_ACCENT, None,
            &TaskbarColors::default(), Some(&t),
        );
        assert!(acc.accent_bar_active);
        assert_ne!(acc.bar_bg, t.canvas);
        let cols = TaskbarColors { background: Some((1, 2, 3)), ..Default::default() };
        let ov = ResolvedPalette::resolve_styled(
            ThemeMode::Dark, BarStyle::Modern, false, DEFAULT_ACCENT, None, &cols, Some(&t),
        );
        assert_eq!(ov.bar_bg, (1, 2, 3));
    }

    #[test]
    fn titanium_hover_tile_is_a_rounded_pill_classic_stays_square() {
        use nfua_common_rs::shm_surface::ShmSurface;
        let scale = 2.0f32;
        let sz = 80;
        let px = |s: &ShmSurface, x: i32, y: i32| {
            let o = ((y * sz + x) * 4) as usize;
            let d = s.pixels();
            (d[o + 2], d[o + 1], d[o])
        };
        let bar = (0x06, 0x07, 0x09);
        let fill = (0x24, 0x2b, 0x3a);
        let mut s = ShmSurface::new_offscreen(sz as u32, sz as u32);
        s.clear(bar);
        let r = (tile_radius_lpx(true) as f32 * scale).round();
        crate::glyphs::draw_rounded_tile(&mut s, 0, 0, sz, sz, r, fill, None);
        assert_eq!(px(&s, 0, 0), bar, "rounded pill corner stays bar surface");
        assert_eq!(px(&s, sz - 1, sz - 1), bar);
        assert_eq!(px(&s, sz / 2, 0), fill);
        assert_eq!(px(&s, sz / 2, sz / 2), fill);
        // Classic bar style: square highlight fill (0 radius) covers the corner.
        let mut c = ShmSurface::new_offscreen(sz as u32, sz as u32);
        c.clear(bar);
        c.fill_rect(0, 0, sz, sz, fill);
        assert_eq!(px(&c, 0, 0), fill);
    }

    #[test]
    fn cozy_warm_and_pastel_modern_colors_propagate_while_preserving_obsidian_and_defaults() {
        use nfua_common_rs::themes_gallery::{apply_theme_to_config_dir, find_theme};

        let base = std::env::temp_dir().join(format!(
            "nfua-tb-warm-test-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        for id in ["warm-cream", "latte-linen", "sakura-pastel", "sky-pastel"] {
            let preset = find_theme(id).unwrap();
            let dir = base.join(id);
            apply_theme_to_config_dir(preset, &dir).unwrap();
            let tok = resolve_shell_modern_tokens_from(
                &dir.join("shell/theme.json"),
                true,
                preset.accent_hex,
            );
            assert!(tok.is_light, "{id} must stay light");
            assert_eq!(tok.canvas, preset.surface_bg, "{id} canvas");
            assert_eq!(tok.card, preset.card_bg, "{id} card");
            assert_eq!(tok.text, preset.text_fg, "{id} ink");
            assert_ne!(tok.canvas, (0xf5, 0xf6, 0xf9), "{id} must not revert to cold light white");
            assert!(
                contrast_f(rgbf(tok.accent), rgbf(tok.card)) >= 3.5,
                "{id} accent contrast against card"
            );
            assert!(
                contrast_f(rgbf(tok.text), rgbf(tok.card)) >= 4.5,
                "{id} text contrast against card"
            );

            // When no explicit taskbar background override is set, Titanium Neon adopts warm paper.
            let pal = ResolvedPalette::resolve_styled(
                ThemeMode::Light,
                BarStyle::Modern,
                false,
                tok.accent,
                None,
                &TaskbarColors::default(),
                Some(&tok),
            );
            assert_eq!(pal.bar_bg, preset.surface_bg);
            assert_eq!(pal.run_bg, preset.card_bg);
            assert_eq!(pal.search_bg, preset.card_bg);
            assert_eq!(pal.text_col, preset.text_fg);
        }

        // NFUA Obsidian preserves exact deep dark tokens & obsidian canvas/card.
        let obs = find_theme("nfua-obsidian").unwrap();
        let obs_dir = base.join("obsidian");
        apply_theme_to_config_dir(obs, &obs_dir).unwrap();
        let obs_tok = resolve_shell_modern_tokens_from(
            &obs_dir.join("shell/theme.json"),
            false,
            obs.accent_hex,
        );
        assert!(!obs_tok.is_light);
        assert_eq!(obs_tok.canvas, (0x0b, 0x10, 0x18));
        assert_eq!(obs_tok.card, (0x10, 0x18, 0x26));

        // Empty overrides preserve ModernTokens::for_palette pixel-for-pixel.
        let empty = Map::new();
        assert_eq!(
            resolve_modern_tokens_with(ModernPaletteId::TitaniumNeon, false, "#0078d7", &empty),
            ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#0078d7")
        );
        assert_eq!(
            resolve_modern_tokens_with(ModernPaletteId::TitaniumNeon, true, "#0078d7", &empty),
            ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, true, "#0078d7")
        );

        // Dark overrides must not leak into Light mode, and Light overrides must not leak into Dark.
        let warm = find_theme("warm-cream").unwrap();
        assert_eq!(
            resolve_modern_tokens_with(
                ModernPaletteId::TitaniumNeon,
                true,
                "#0078d7",
                &obs.modern_colors_map()
            ),
            ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, true, "#0078d7")
        );
        assert_eq!(
            resolve_modern_tokens_with(
                ModernPaletteId::TitaniumNeon,
                false,
                "#0078d7",
                &warm.modern_colors_map()
            ),
            ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#0078d7")
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    fn rgbf(c: Rgb) -> (f64, f64, f64) {
        (c.0 as f64, c.1 as f64, c.2 as f64)
    }
}
