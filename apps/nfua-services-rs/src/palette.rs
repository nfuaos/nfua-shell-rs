//! NFUA 5.0 (C6 — Titanium Neon + Clean Light) color palettes for NFUA Services,
//! backed by `nfua_common_rs::modern_ui::ModernTokens`.
//!
//! Honors `modern_palette` & `modern_colors` from `theme.json`, and supports both
//! rounded (Titanium Neon default) and sharp (`sharp = true` when `app_ui_styles.services`
//! is `"classic"` or `$NFUA_SERVICES_CORNERS=sharp`) corner geometry.

use std::env;

use nfua_common_rs::config;
use nfua_common_rs::modern_ui::{self, mix_rgb as modern_mix, ModernTokens};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::theme::{self, UiStyle};
use serde_json::Value;

/// Text and glyphs on the solid green / red status buttons (not accent-coloured).
pub const ON_STATUS: (u8, u8, u8) = (0xff, 0xff, 0xff);

/// Returns `true` when Services should use crisp `0`-radius sharp corners instead of
/// rounded Titanium Neon corners (explicit per-app `"classic"` override in `theme.json`
/// or `$NFUA_SERVICES_CORNERS=sharp`). Defaults to `false` (rounded NFUA 5.0).
pub fn should_use_sharp_corners() -> bool {
    if let Ok(pin) = env::var("NFUA_SERVICES_CORNERS") {
        let t = pin.trim().to_ascii_lowercase();
        if t == "sharp" || t == "classic" || t == "0" {
            return true;
        }
        if t == "rounded" || t == "modern" {
            return false;
        }
    }
    let map = config::read(&theme::theme_file());
    map.get("app_ui_styles")
        .and_then(Value::as_object)
        .and_then(|o| o.get("services"))
        .and_then(Value::as_str)
        .and_then(UiStyle::from_str_opt)
        .is_some_and(|s| s == UiStyle::Classic)
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub tok: ModernTokens,
    pub light: bool,
    pub sharp: bool,
    // Surfaces & borders
    pub canvas: (u8, u8, u8),
    pub card: (u8, u8, u8),
    pub card_elevated: (u8, u8, u8),
    pub chrome: (u8, u8, u8),
    pub hairline: (u8, u8, u8),
    pub border_strong: (u8, u8, u8),
    pub input_bg: (u8, u8, u8),
    pub code_bg: (u8, u8, u8),
    pub code_text: (u8, u8, u8),
    pub code_err: (u8, u8, u8),
    pub code_warn: (u8, u8, u8),

    // Text
    pub text: (u8, u8, u8),
    pub text_secondary: (u8, u8, u8),
    pub text_muted: (u8, u8, u8),
    pub on_accent: (u8, u8, u8),

    // Row & control states
    pub row_hover: (u8, u8, u8),
    pub row_selected: (u8, u8, u8),
    pub btn_bg: (u8, u8, u8),
    pub btn_hover: (u8, u8, u8),
    pub scroll_track: (u8, u8, u8),
    pub scroll_thumb: (u8, u8, u8),
    pub scroll_thumb_hover: (u8, u8, u8),

    // Accent
    pub accent: (u8, u8, u8),
    pub accent_soft: (u8, u8, u8),
    pub accent_border: (u8, u8, u8),

    // Status pills (Running / Failed / Paused / Stopped)
    pub emerald: (u8, u8, u8),
    pub emerald_bg: (u8, u8, u8),
    pub emerald_border: (u8, u8, u8),
    pub crimson: (u8, u8, u8),
    pub crimson_bg: (u8, u8, u8),
    pub crimson_border: (u8, u8, u8),
    pub amber: (u8, u8, u8),
    pub amber_bg: (u8, u8, u8),
    pub amber_border: (u8, u8, u8),
    pub muted_pill_bg: (u8, u8, u8),
    pub muted_pill_text: (u8, u8, u8),
    pub muted_pill_border: (u8, u8, u8),

    // Scope badges
    pub scope_sys_bg: (u8, u8, u8),
    pub scope_sys_text: (u8, u8, u8),
    pub scope_sys_border: (u8, u8, u8),
    pub scope_usr_bg: (u8, u8, u8),
    pub scope_usr_text: (u8, u8, u8),
    pub scope_usr_border: (u8, u8, u8),

    // Icon palette
    pub glyph: (u8, u8, u8),
    pub glyph_dim: (u8, u8, u8),
    pub paper: (u8, u8, u8),
    pub paper_line: (u8, u8, u8),
    pub gear: (u8, u8, u8),
    pub gear_dark: (u8, u8, u8),
}

impl Palette {
    pub fn for_mode(light: bool, accent_hex: &str) -> Self {
        Self::for_mode_style(light, accent_hex, should_use_sharp_corners())
    }

    pub fn for_mode_style(light: bool, accent_hex: &str, sharp: bool) -> Self {
        let mut tok = ModernTokens::from_mode_accent(light, accent_hex);
        if sharp {
            tok.r_window = 0;
            tok.r_card = 0;
            tok.r_input = 0;
            tok.r_tile = 0;
            tok.r_pill = 0;
        }
        let accent = tok.accent;
        let on_accent = tok.accent_ink;
        let card = tok.card;

        if light {
            let emerald_bg = modern_mix(card, tok.success, 0.13);
            let emerald = theme::ensure_visible_on_bg((0x15, 0x80, 0x3d), emerald_bg, 4.5);
            let crimson_bg = modern_mix(card, tok.danger, 0.11);
            let crimson = theme::ensure_visible_on_bg((0xc8, 0x1e, 0x1e), crimson_bg, 4.5);
            let amber_bg = modern_mix(card, tok.warning, 0.14);
            let amber = theme::ensure_visible_on_bg((0x9a, 0x42, 0x06), amber_bg, 4.5);
            let muted_pill_bg = tok.card2;
            let muted_pill_text = theme::ensure_visible_on_bg(tok.muted, muted_pill_bg, 4.5);
            let scope_sys_bg = (0xe6, 0xf2, 0xfc);
            let scope_sys_text =
                theme::ensure_visible_on_bg((0x03, 0x69, 0xa1), scope_sys_bg, 4.5);
            let scope_usr_bg = (0xf1, 0xeb, 0xfe);
            let scope_usr_text =
                theme::ensure_visible_on_bg((0x6d, 0x28, 0xd9), scope_usr_bg, 4.5);

            Self {
                tok,
                light: true,
                sharp,
                canvas: tok.canvas,
                card,
                card_elevated: tok.card2,
                chrome: tok.sidebar,
                hairline: tok.border,
                border_strong: tok.border_strong,
                input_bg: tok.card,
                code_bg: (0x16, 0x1a, 0x22),
                code_text: (0xd5, 0xdc, 0xe6),
                code_err: (0xf8, 0x71, 0x71),
                code_warn: (0xfb, 0xbf, 0x24),
                text: tok.text,
                text_secondary: modern_mix(tok.text, tok.muted, 0.45),
                text_muted: tok.muted,
                on_accent,
                row_hover: tok.hover,
                row_selected: tok.accent_soft,
                btn_bg: tok.card2,
                btn_hover: tok.hover,
                scroll_track: tok.sidebar,
                scroll_thumb: tok.border_strong,
                scroll_thumb_hover: modern_mix(tok.border_strong, tok.text, 0.25),
                accent,
                accent_soft: tok.accent_soft,
                accent_border: modern_mix(tok.border, accent, 0.55),
                emerald,
                emerald_bg,
                emerald_border: modern_mix(tok.border, emerald, 0.45),
                crimson,
                crimson_bg,
                crimson_border: modern_mix(tok.border, crimson, 0.45),
                amber,
                amber_bg,
                amber_border: modern_mix(tok.border, amber, 0.45),
                muted_pill_bg,
                muted_pill_text,
                muted_pill_border: tok.border,
                scope_sys_bg,
                scope_sys_text,
                scope_sys_border: modern_mix(tok.border, scope_sys_text, 0.35),
                scope_usr_bg,
                scope_usr_text,
                scope_usr_border: modern_mix(tok.border, scope_usr_text, 0.35),
                glyph: (0x38, 0x40, 0x4c),
                glyph_dim: (0x98, 0xa1, 0xae),
                paper: tok.card,
                paper_line: (0x6b, 0x73, 0x80),
                gear: (0x76, 0x83, 0x94),
                gear_dark: (0x45, 0x50, 0x5e),
            }
        } else {
            let emerald_bg = modern_mix(card, (0x10, 0xb9, 0x81), 0.16);
            let emerald = theme::ensure_visible_on_bg((0x34, 0xd3, 0x99), emerald_bg, 4.5);
            let crimson_bg = modern_mix(card, tok.danger, 0.20);
            let crimson = theme::ensure_visible_on_bg((0xf8, 0x71, 0x71), crimson_bg, 4.5);
            let amber_bg = modern_mix(card, tok.warning, 0.18);
            let amber = theme::ensure_visible_on_bg((0xfb, 0xbf, 0x24), amber_bg, 4.5);
            let muted_pill_bg = tok.card2;
            let muted_pill_text = theme::ensure_visible_on_bg(
                modern_mix(tok.muted, tok.text, 0.22),
                muted_pill_bg,
                4.5,
            );
            let scope_sys_bg = modern_mix(card, (0x38, 0xbd, 0xf8), 0.16);
            let scope_sys_text =
                theme::ensure_visible_on_bg((0x7d, 0xd3, 0xfc), scope_sys_bg, 4.5);
            let scope_usr_bg = modern_mix(card, (0xa7, 0x8b, 0xfa), 0.18);
            let scope_usr_text =
                theme::ensure_visible_on_bg((0xc4, 0xb5, 0xfd), scope_usr_bg, 4.5);

            Self {
                tok,
                light: false,
                sharp,
                canvas: tok.canvas,
                card,
                card_elevated: tok.card2,
                chrome: tok.sidebar,
                hairline: tok.border,
                border_strong: tok.border_strong,
                input_bg: tok.sidebar,
                code_bg: tok.canvas,
                code_text: (0xd5, 0xdc, 0xe6),
                code_err: (0xf8, 0x71, 0x71),
                code_warn: (0xfb, 0xbf, 0x24),
                text: tok.text,
                text_secondary: modern_mix(tok.text, tok.muted, 0.45),
                text_muted: tok.muted,
                on_accent,
                row_hover: tok.hover,
                row_selected: tok.accent_soft,
                btn_bg: tok.card2,
                btn_hover: tok.hover,
                scroll_track: tok.sidebar,
                scroll_thumb: tok.border,
                scroll_thumb_hover: tok.border_strong,
                accent,
                accent_soft: tok.accent_soft,
                accent_border: modern_mix(tok.border, accent, 0.65),
                emerald,
                emerald_bg,
                emerald_border: modern_mix(tok.border, (0x22, 0xc5, 0x5e), 0.50),
                crimson,
                crimson_bg,
                crimson_border: modern_mix(tok.border, tok.danger, 0.52),
                amber,
                amber_bg,
                amber_border: modern_mix(tok.border, tok.warning, 0.52),
                muted_pill_bg,
                muted_pill_text,
                muted_pill_border: tok.border,
                scope_sys_bg,
                scope_sys_text,
                scope_sys_border: modern_mix(tok.border, scope_sys_text, 0.40),
                scope_usr_bg,
                scope_usr_text,
                scope_usr_border: modern_mix(tok.border, scope_usr_text, 0.40),
                glyph: (0xe2, 0xe6, 0xed),
                glyph_dim: tok.muted,
                paper: tok.card2,
                paper_line: tok.muted,
                gear: (0xa2, 0xae, 0xbd),
                gear_dark: (0x64, 0x71, 0x82),
            }
        }
    }

    #[inline]
    pub fn rad(&self, r_lpx: i32, w: i32, h: i32, scale: f32) -> i32 {
        if self.sharp {
            0
        } else {
            ModernTokens::radius_px(r_lpx, w, h, scale)
        }
    }

    #[inline]
    pub fn card_rad(&self, w: i32, h: i32, scale: f32) -> i32 {
        self.rad(self.tok.r_card, w, h, scale)
    }

    #[inline]
    pub fn input_rad(&self, w: i32, h: i32, scale: f32) -> i32 {
        self.rad(self.tok.r_input, w, h, scale)
    }

    #[inline]
    pub fn tile_rad(&self, w: i32, h: i32, scale: f32) -> i32 {
        self.rad(self.tok.r_tile, w, h, scale)
    }

    #[inline]
    pub fn pill_rad(&self, w: i32, h: i32, scale: f32) -> i32 {
        self.rad(self.tok.r_pill, w, h, scale)
    }

    /// Draw an elevated Titanium Neon card (rounded or sharp 0-radius).
    pub fn draw_card(&self, surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, scale: f32) {
        if self.sharp {
            let bw = (1.0 * scale).round().max(1.0) as i32;
            surf.fill_rect(x, y, w, h, self.card);
            surf.stroke_rect(x, y, w, h, bw, self.hairline);
        } else {
            modern_ui::draw_card(surf, x, y, w, h, scale, &self.tok);
        }
    }
}

#[cfg(test)]
mod contrast_tests {
    use super::*;

    /// Pitch-black, pure-white and mid-tone accents must never blend into the window.
    #[test]
    fn accent_stays_visible_and_readable() {
        for light in [false, true] {
            for acc in ["#000000", "#ffffff", "#202020", "#f0f0f0", "#ffff00", "#0078d7"] {
                let p = Palette::for_mode_style(light, acc, false);
                let r = theme::contrast_ratio_rgb(p.accent, p.canvas);
                assert!(r >= 3.5, "{acc} light={light}: {r:.2}");
                assert_eq!(
                    p.on_accent,
                    theme::contrast_ink(p.accent),
                    "{acc} light={light}"
                );
            }
        }
    }

    #[test]
    fn status_and_scope_pills_have_legible_contrast() {
        for light in [false, true] {
            let p = Palette::for_mode_style(light, "#0078d7", false);
            assert!(
                theme::contrast_ratio_rgb(p.emerald, p.emerald_bg) >= 4.5,
                "emerald light={light}"
            );
            assert!(
                theme::contrast_ratio_rgb(p.crimson, p.crimson_bg) >= 4.5,
                "crimson light={light}"
            );
            assert!(
                theme::contrast_ratio_rgb(p.amber, p.amber_bg) >= 4.5,
                "amber light={light}"
            );
            assert!(
                theme::contrast_ratio_rgb(p.muted_pill_text, p.muted_pill_bg) >= 4.5,
                "muted pill light={light}"
            );
            assert!(
                theme::contrast_ratio_rgb(p.scope_sys_text, p.scope_sys_bg) >= 4.5,
                "sys pill light={light}"
            );
            assert!(
                theme::contrast_ratio_rgb(p.scope_usr_text, p.scope_usr_bg) >= 4.5,
                "usr pill light={light}"
            );
        }
    }

    #[test]
    fn sharp_mode_collapses_radii_while_rounded_uses_modern_tokens() {
        let rnd = Palette::for_mode_style(false, "#0078d7", false);
        assert!(!rnd.sharp);
        assert_eq!(rnd.card_rad(200, 120, 2.0), 24);
        assert_eq!(rnd.input_rad(200, 60, 2.0), 20);
        assert_eq!(rnd.input_rad(200, 32, 2.0), 16);
        assert_eq!(rnd.pill_rad(100, 60, 2.0), 30);

        let shp = Palette::for_mode_style(false, "#0078d7", true);
        assert!(shp.sharp);
        assert_eq!(shp.card_rad(200, 120, 2.0), 0);
        assert_eq!(shp.input_rad(200, 32, 2.0), 0);
        assert_eq!(shp.pill_rad(100, 30, 2.0), 0);
    }
}
