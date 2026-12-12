//! NFUA 5.0 (C6 — Titanium Neon Dark / Clean Light + Cozy Warm/Pastel `modern_colors` +
//! `UiStyle` Modern Rounded vs Classic Sharp) palettes for NFUA System Management Hub,
//! preserving all icon & dialog roles.

use std::env;
use std::path::Path;

use nfua_common_rs::config;
use nfua_common_rs::modern_ui::{self, mix_rgb, ModernPaletteId, ModernTokens};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::theme::{self, ThemeMode, UiStyle};
use serde_json::{Map, Value};

pub type Rgb = (u8, u8, u8);

fn parse_ui_style(s: &str) -> Option<UiStyle> {
    match s.trim().to_ascii_lowercase().as_str() {
        "classic" | "legacy" | "sharp" | "square" | "0" => Some(UiStyle::Classic),
        "modern" | "soft_fluent" | "fluent" | "rounded" | "round" | "1" => Some(UiStyle::Modern),
        _ => None,
    }
}

/// Resolve active `UiStyle` (`Modern` rounded vs `Classic` sharp) from env pins or
/// `theme.json` (`corner_style`, `app_ui_styles.compmgmt`, `ui_style`). Defaults to `Modern`.
pub fn resolve_ui_style() -> UiStyle {
    resolve_ui_style_from(&theme::theme_file())
}

pub fn resolve_ui_style_from(path: &Path) -> UiStyle {
    for var in [
        "NFUA_COMPMGMT_CORNERS",
        "NFUA_SHELL_CORNER_STYLE",
        "NFUA_SHELL_UI_STYLE",
    ] {
        if let Ok(pin) = env::var(var) {
            if let Some(style) = parse_ui_style(&pin) {
                return style;
            }
        }
    }
    let map = config::read(path);
    if let Some(style) = map
        .get("corner_style")
        .and_then(Value::as_str)
        .and_then(parse_ui_style)
    {
        return style;
    }
    if let Some(apps) = map.get("app_ui_styles").and_then(Value::as_object) {
        for key in ["compmgmt", "nfua-compmgmt"] {
            if let Some(style) = apps
                .get(key)
                .and_then(Value::as_str)
                .and_then(parse_ui_style)
            {
                return style;
            }
        }
    }
    if let Some(style) = map
        .get("ui_style")
        .and_then(Value::as_str)
        .and_then(parse_ui_style)
    {
        return style;
    }
    UiStyle::Modern
}

fn ensure_accent_on_surfaces(
    raw_acc: Rgb,
    card: Rgb,
    canvas: Rgb,
    sidebar: Rgb,
    min_ratio: f64,
) -> Rgb {
    let mut acc = theme::ensure_visible_on_bg(raw_acc, card, min_ratio);
    if theme::contrast_ratio_rgb(acc, canvas) < min_ratio {
        acc = theme::ensure_visible_on_bg(acc, canvas, min_ratio);
    }
    if theme::contrast_ratio_rgb(acc, sidebar) < min_ratio {
        acc = theme::ensure_visible_on_bg(acc, sidebar, min_ratio);
    }
    let min_c = theme::contrast_ratio_rgb(acc, card)
        .min(theme::contrast_ratio_rgb(acc, canvas))
        .min(theme::contrast_ratio_rgb(acc, sidebar));
    if min_c < min_ratio {
        let w_min = theme::contrast_ratio_rgb((255, 255, 255), card)
            .min(theme::contrast_ratio_rgb((255, 255, 255), canvas))
            .min(theme::contrast_ratio_rgb((255, 255, 255), sidebar));
        let k_min = theme::contrast_ratio_rgb((0, 0, 0), card)
            .min(theme::contrast_ratio_rgb((0, 0, 0), canvas))
            .min(theme::contrast_ratio_rgb((0, 0, 0), sidebar));
        acc = if w_min >= k_min {
            (255, 255, 255)
        } else {
            (0, 0, 0)
        };
    }
    acc
}

/// Resolve `ModernTokens` supporting Dark, Clean Light, built-in `ModernPaletteId`,
/// Cozy Warm / Pastel `modern_colors` overrides in BOTH light & dark modes, and `UiStyle`.
pub fn resolve_tokens_with(
    palette: ModernPaletteId,
    is_light: bool,
    accent_hex: &str,
    overrides: &Map<String, Value>,
    ui_style: UiStyle,
) -> ModernTokens {
    let mut tok = ModernTokens::for_palette(palette, is_light, accent_hex);
    if !overrides.is_empty() {
        tok.apply_overrides(overrides);
    }

    tok.accent = ensure_accent_on_surfaces(tok.accent, tok.card, tok.canvas, tok.sidebar, 3.5);
    tok.accent_ink = theme::contrast_ink(tok.accent);
    tok.accent_soft = mix_rgb(tok.card, tok.accent, if is_light { 0.14 } else { 0.24 });
    tok.text = theme::ensure_visible_on_bg(tok.text, tok.card, 7.0);
    if theme::contrast_ratio_rgb(tok.text, tok.canvas) < 7.0 {
        tok.text = theme::ensure_visible_on_bg(tok.text, tok.canvas, 7.0);
    }
    tok.muted = theme::ensure_visible_on_bg(tok.muted, tok.card, 4.5);
    if theme::contrast_ratio_rgb(tok.muted, tok.sidebar) < 4.5 {
        tok.muted = theme::ensure_visible_on_bg(tok.muted, tok.sidebar, 4.5);
    }

    if ui_style == UiStyle::Classic {
        tok.r_window = 0;
        tok.r_card = 0;
        tok.r_input = 0;
        tok.r_tile = 0;
        tok.r_pill = 0;
    }
    tok
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MmcPalette {
    pub light: bool,
    pub ui_style: UiStyle,
    pub tok: ModernTokens,
    // Modern 2-pane Hub surfaces
    pub canvas: Rgb,
    pub sidebar: Rgb,
    pub card: Rgb,
    pub card_hover: Rgb,
    pub hairline: Rgb,
    pub border_strong: Rgb,
    pub divider: Rgb,
    pub text_muted: Rgb,
    pub pill_bg: Rgb,
    pub nav_hover: Rgb,
    pub nav_active: Rgb,
    pub accent_soft: Rgb,
    pub accent_border: Rgb,
    pub table_head: Rgb,
    pub table_row_hover: Rgb,
    pub row_alt: Rgb,
    pub track: Rgb,
    pub badge_ok_bg: Rgb,
    pub badge_ok_fg: Rgb,
    pub badge_warn_bg: Rgb,
    pub badge_warn_fg: Rgb,
    pub badge_info_bg: Rgb,
    pub badge_info_fg: Rgb,
    pub badge_muted_bg: Rgb,
    pub badge_muted_fg: Rgb,
    // Core UI & dialog roles (retained for icons.rs & dialogs_local.rs)
    pub tree: Rgb,
    pub tree_text: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub disabled_text: Rgb,
    pub border: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_border: Rgb,
    pub tree_sel: Rgb,
    pub tree_sel_text: Rgb,
    pub accent: Rgb,
    pub scroll_handle: Rgb,
    pub dialog: Rgb,
    pub dialog_strip: Rgb,
    pub dialog_strip_line: Rgb,
    pub field: Rgb,
    pub field_border: Rgb,
    pub field_text: Rgb,
    // Drawn vector icon palette roles
    pub glyph: Rgb,
    pub glyph_dim: Rgb,
    pub paper: Rgb,
    pub paper_line: Rgb,
    pub folder: Rgb,
    pub folder_dark: Rgb,
    pub blue: Rgb,
    pub green: Rgb,
    pub red: Rgb,
    pub gear: Rgb,
    pub gear_dark: Rgb,
    pub screen: Rgb,
    pub screen_glow: Rgb,
    pub case_col: Rgb,
    pub case_dark: Rgb,
    pub disk: Rgb,
    pub disk_dark: Rgb,
    pub person: Rgb,
    pub person_dark: Rgb,
    pub chart: Rgb,
}

impl MmcPalette {
    pub fn for_mode(mode: ThemeMode, accent_hex: &str) -> Self {
        Self::for_mode_style(mode, accent_hex, resolve_ui_style())
    }

    pub fn for_mode_style(mode: ThemeMode, accent_hex: &str, ui_style: UiStyle) -> Self {
        let is_light = mode == ThemeMode::Light;
        let palette = modern_ui::current_palette_id();
        let overrides = modern_ui::current_custom_colors();
        let tok = resolve_tokens_with(palette, is_light, accent_hex, &overrides, ui_style);
        Self::for_tokens(tok, ui_style)
    }

    pub fn for_tokens(mut tok: ModernTokens, ui_style: UiStyle) -> Self {
        if ui_style == UiStyle::Classic {
            tok.r_window = 0;
            tok.r_card = 0;
            tok.r_input = 0;
            tok.r_tile = 0;
            tok.r_pill = 0;
        }
        let light = tok.is_light;
        let card = tok.card;
        let canvas = tok.canvas;
        let sidebar = tok.sidebar;
        let accent = ensure_accent_on_surfaces(tok.accent, card, canvas, sidebar, 3.5);
        tok.accent = accent;
        tok.accent_ink = theme::contrast_ink(accent);
        tok.accent_soft = mix_rgb(card, accent, if light { 0.14 } else { 0.24 });

        let text = theme::ensure_visible_on_bg(tok.text, card, 7.0);
        let tree_text = theme::ensure_visible_on_bg(tok.text, sidebar, 7.0);
        let text_dim = theme::ensure_visible_on_bg(tok.muted, card, 4.5);
        let text_muted = theme::ensure_visible_on_bg(tok.muted, sidebar, 4.5);
        let disabled_text = mix_rgb(tok.muted, card, if light { 0.36 } else { 0.42 });

        let nav_active = tok.accent_soft;
        let accent_border = mix_rgb(tok.border, accent, if light { 0.34 } else { 0.48 });
        let divider = mix_rgb(card, tok.border, 0.55);
        let row_alt = mix_rgb(card, tok.card2, if light { 0.68 } else { 0.55 });
        let field = if light { card } else { tok.card2 };
        let button = if light { card } else { tok.card2 };
        let field_text = theme::ensure_visible_on_bg(text, field, 7.0);

        let badge_ok_bg = mix_rgb(card, tok.success, if light { 0.13 } else { 0.19 });
        let badge_ok_fg = theme::ensure_visible_on_bg(
            if light {
                mix_rgb(tok.success, (0, 0, 0), 0.34)
            } else {
                mix_rgb(tok.success, (255, 255, 255), 0.18)
            },
            badge_ok_bg,
            4.5,
        );

        let badge_warn_bg = mix_rgb(card, tok.warning, if light { 0.14 } else { 0.20 });
        let badge_warn_fg = theme::ensure_visible_on_bg(
            if light {
                mix_rgb(tok.warning, (0, 0, 0), 0.38)
            } else {
                mix_rgb(tok.warning, (255, 255, 255), 0.18)
            },
            badge_warn_bg,
            4.5,
        );

        let badge_info_bg = mix_rgb(card, accent, if light { 0.14 } else { 0.22 });
        let badge_info_fg = theme::ensure_visible_on_bg(
            if light {
                mix_rgb(accent, text, 0.28)
            } else {
                mix_rgb(accent, (255, 255, 255), 0.35)
            },
            badge_info_bg,
            4.5,
        );

        let badge_muted_bg = tok.card2;
        let badge_muted_fg = theme::ensure_visible_on_bg(tok.muted, badge_muted_bg, 4.5);

        let glyph = if light {
            theme::ensure_visible_on_bg(mix_rgb(text, tok.muted, 0.18), sidebar, 7.0)
        } else {
            theme::ensure_visible_on_bg(mix_rgb(text, tok.muted, 0.12), sidebar, 7.0)
        };
        let glyph_dim = mix_rgb(tok.muted, sidebar, 0.30);

        let blue = theme::ensure_visible_on_bg(
            if light { (0x00, 0x63, 0xb1) } else { (0x4c, 0xc2, 0xff) },
            card,
            3.5,
        );
        let green = theme::ensure_visible_on_bg(tok.success, card, 3.5);
        let red = theme::ensure_visible_on_bg(tok.danger, card, 3.5);

        Self {
            light,
            ui_style,
            tok,
            canvas,
            sidebar,
            card,
            card_hover: if light {
                mix_rgb(card, tok.hover, 0.65)
            } else {
                tok.hover
            },
            hairline: tok.border,
            border_strong: tok.border_strong,
            divider,
            text_muted,
            pill_bg: tok.card2,
            nav_hover: tok.hover,
            nav_active,
            accent_soft: tok.accent_soft,
            accent_border,
            table_head: tok.card2,
            table_row_hover: tok.hover,
            row_alt,
            track: tok.card2,
            badge_ok_bg,
            badge_ok_fg,
            badge_warn_bg,
            badge_warn_fg,
            badge_info_bg,
            badge_info_fg,
            badge_muted_bg,
            badge_muted_fg,
            tree: card,
            tree_text,
            text,
            text_dim,
            disabled_text,
            border: tok.border,
            button,
            button_hover: tok.hover,
            button_border: tok.border_strong,
            tree_sel: accent,
            tree_sel_text: tok.accent_ink,
            accent,
            scroll_handle: tok.border_strong,
            dialog: canvas,
            dialog_strip: sidebar,
            dialog_strip_line: tok.border,
            field,
            field_border: tok.border_strong,
            field_text,
            glyph,
            glyph_dim,
            paper: if light { card } else { tok.card2 },
            paper_line: text_dim,
            folder: if light { (0xf0, 0xc4, 0x46) } else { (0xeb, 0xbc, 0x4e) },
            folder_dark: if light { (0xc5, 0x94, 0x1c) } else { (0xb8, 0x8a, 0x22) },
            blue,
            green,
            red,
            gear: if light { (0x85, 0x92, 0xa2) } else { (0xa8, 0xb4, 0xc4) },
            gear_dark: if light { (0x4d, 0x59, 0x66) } else { (0x6c, 0x7a, 0x88) },
            screen: if light { (0x1f, 0x6f, 0xc5) } else { (0x2b, 0x6c, 0xb0) },
            screen_glow: if light { (0x9f, 0xd0, 0xff) } else { (0x7f, 0xb8, 0xf0) },
            case_col: if light { (0x8f, 0x9a, 0xa6) } else { (0x9a, 0xa6, 0xb2) },
            case_dark: if light { (0x4d, 0x59, 0x66) } else { (0x4b, 0x56, 0x62) },
            disk: if light { (0xc9, 0xd0, 0xd7) } else { (0xb8, 0xc0, 0xc8) },
            disk_dark: if light { (0x5f, 0x6a, 0x75) } else { (0x59, 0x63, 0x6d) },
            person: if light { (0x2f, 0x7e, 0xd8) } else { (0x4c, 0x8f, 0xd6) },
            person_dark: if light { (0x1b, 0x4f, 0x8a) } else { (0x24, 0x58, 0x8f) },
            chart: green,
        }
    }

    /// Physical pixel corner radius honoring `ui_style` (`0` in `Classic`).
    pub fn rad(&self, logical_r: i32, w: i32, h: i32, scale: f32) -> i32 {
        if self.ui_style == UiStyle::Classic {
            0
        } else {
            ModernTokens::radius_px(logical_r, w, h, scale)
        }
    }

    pub fn card_rad(&self, w: i32, h: i32, scale: f32) -> i32 {
        self.rad(self.tok.r_card, w, h, scale)
    }

    pub fn tile_rad(&self, w: i32, h: i32, scale: f32) -> i32 {
        self.rad(self.tok.r_tile, w, h, scale)
    }

    pub fn input_rad(&self, w: i32, h: i32, scale: f32) -> i32 {
        self.rad(self.tok.r_input, w, h, scale)
    }

    pub fn pill_rad(&self, w: i32, h: i32, scale: f32) -> i32 {
        self.rad(self.tok.r_pill, w, h, scale)
    }

    /// Draw an elevated card with style-aware corners (`Modern` rounded or `Classic` sharp)
    /// and a crisp hairline border.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_elevated_card(
        &self,
        surf: &mut ShmSurface,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        logical_r: i32,
        scale: f32,
        fill: Rgb,
        border: Rgb,
    ) {
        if w <= 0 || h <= 0 {
            return;
        }
        let r = self.rad(logical_r, w, h, scale);
        let bw = (1.0 * scale).round().max(1.0) as i32;
        modern_ui::fill_rounded_rect(surf, x, y, w, h, r, fill);
        modern_ui::stroke_rounded_rect(surf, x, y, w, h, r, bw, border);
    }

    /// Readable text / glyph colour on `fill` (accent, or its hover shade).
    pub fn ink_on(&self, fill: Rgb) -> Rgb {
        theme::contrast_ink(fill)
    }

    pub fn accent_hover(&self) -> Rgb {
        if self.light {
            mix_rgb(self.accent, (0, 0, 0), 0.12)
        } else {
            mix_rgb(self.accent, (255, 255, 255), 0.16)
        }
    }

    pub fn accent_tint(&self, bg: Rgb, alpha: f32) -> Rgb {
        mix_rgb(bg, self.accent, alpha)
    }
}

#[cfg(test)]
mod contrast_tests {
    use super::*;
    use nfua_common_rs::themes_gallery;

    /// Pitch-black, pure-white and mid-tone accents must never blend into the window.
    #[test]
    fn accent_stays_visible_and_readable() {
        for light in [false, true] {
            for acc in ["#000000", "#ffffff", "#202020", "#f0f0f0", "#ffff00", "#0078d7"] {
                let p = MmcPalette::for_mode(
                    if light { ThemeMode::Light } else { ThemeMode::Dark },
                    acc,
                );
                let r = theme::contrast_ratio_rgb(p.accent, p.sidebar);
                assert!(r >= 3.5, "{acc} light={light}: {r:.2}");
                assert_eq!(
                    p.tree_sel_text,
                    theme::contrast_ink(p.accent),
                    "{acc} light={light}"
                );
            }
        }
    }

    #[test]
    fn warm_cream_and_pastel_modern_colors_apply_with_high_contrast() {
        for preset_id in ["warm-cream", "latte-linen", "sakura-pastel", "sky-pastel", "amber-dusk"] {
            let preset = themes_gallery::find_theme(preset_id).expect("preset exists");
            let colors = preset.modern_colors_map();
            let tok = resolve_tokens_with(
                preset.modern_palette_id(),
                !preset.dark_mode,
                preset.accent_hex,
                &colors,
                UiStyle::Modern,
            );
            let p = MmcPalette::for_tokens(tok, UiStyle::Modern);
            assert_eq!(p.canvas, preset.surface_bg, "{preset_id} canvas");
            assert_eq!(p.card, preset.card_bg, "{preset_id} card");
            assert!(theme::contrast_ratio_rgb(p.text, p.card) >= 7.0, "{preset_id} text/card");
            assert!(theme::contrast_ratio_rgb(p.text, p.canvas) >= 7.0, "{preset_id} text/canvas");
            assert!(theme::contrast_ratio_rgb(p.text, p.nav_active) >= 4.5, "{preset_id} text/nav_active");
            assert!(theme::contrast_ratio_rgb(p.tree_text, p.sidebar) >= 7.0, "{preset_id} tree/sidebar");
            assert!(theme::contrast_ratio_rgb(p.text_dim, p.card) >= 4.5, "{preset_id} dim/card");
            assert!(theme::contrast_ratio_rgb(p.badge_ok_fg, p.badge_ok_bg) >= 4.5, "{preset_id} ok badge");
            assert!(theme::contrast_ratio_rgb(p.badge_warn_fg, p.badge_warn_bg) >= 4.5, "{preset_id} warn badge");
            assert!(theme::contrast_ratio_rgb(p.badge_info_fg, p.badge_info_bg) >= 4.5, "{preset_id} info badge");
            assert!(p.card_rad(200, 100, 2.0) > 0);
            assert!(p.pill_rad(100, 30, 2.0) > 0);
        }
    }

    #[test]
    fn ui_style_classic_forces_zero_corner_radii() {
        let classic = MmcPalette::for_mode_style(ThemeMode::Dark, "#0078d7", UiStyle::Classic);
        assert_eq!(classic.ui_style, UiStyle::Classic);
        assert_eq!(classic.card_rad(300, 200, 2.0), 0);
        assert_eq!(classic.tile_rad(60, 60, 2.0), 0);
        assert_eq!(classic.input_rad(200, 36, 2.0), 0);
        assert_eq!(classic.pill_rad(120, 32, 2.0), 0);
        assert_eq!(classic.rad(8, 100, 40, 2.0), 0);

        let modern = MmcPalette::for_mode_style(ThemeMode::Dark, "#0078d7", UiStyle::Modern);
        assert_eq!(modern.ui_style, UiStyle::Modern);
        assert_eq!(modern.card_rad(300, 200, 2.0), 24);
        assert_eq!(modern.pill_rad(120, 32, 2.0), 16);

        let dir = std::env::temp_dir().join(format!("nfua-compmgmt-uistyle-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("theme.json");
        std::fs::write(&p, r#"{"corner_style":"sharp","app_ui_styles":{"compmgmt":"classic"}}"#).unwrap();
        assert_eq!(resolve_ui_style_from(&p), UiStyle::Classic);
        std::fs::write(&p, r#"{"corner_style":"rounded","app_ui_styles":{"compmgmt":"modern"}}"#).unwrap();
        assert_eq!(resolve_ui_style_from(&p), UiStyle::Modern);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
