//! NFUA 5.0 (C6 — Titanium Neon + Clean Light) color palettes for Device Manager,
//! backed by `nfua_common_rs::modern_ui::ModernTokens`.
//!
//! Honors `modern_palette` & `modern_colors` from `theme.json`, and supports both
//! rounded (Titanium Neon default) and sharp (`sharp = true` when `app_ui_styles.devmgr`
//! is `"classic"` or `$NFUA_DEVMGR_CORNERS=sharp`) corner geometry.

use std::env;

use nfua_common_rs::config;
use nfua_common_rs::modern_ui::{self, mix_rgb as modern_mix, ModernTokens};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::theme::{self, ensure_visible_on_bg, ThemeMode, UiStyle};
use serde_json::Value;

pub type Rgb = (u8, u8, u8);

/// Text on solid status buttons (not accent-colored).
pub const ON_STATUS: Rgb = (0xff, 0xff, 0xff);

/// Returns `true` when Device Manager should use sharp `0`-radius corners instead of
/// rounded Titanium Neon corners (`app_ui_styles.devmgr == "classic"` or
/// `$NFUA_DEVMGR_CORNERS=sharp`). Defaults to `false` (rounded NFUA 5.0).
pub fn should_use_sharp_corners() -> bool {
    if let Ok(pin) = env::var("NFUA_DEVMGR_CORNERS") {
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
        .and_then(|o| o.get("devmgr"))
        .and_then(Value::as_str)
        .and_then(UiStyle::from_str_opt)
        .is_some_and(|s| s == UiStyle::Classic)
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub tok: ModernTokens,
    pub light: bool,
    pub sharp: bool,
    pub window: Rgb,
    pub chrome: Rgb,
    pub card: Rgb,
    pub card2: Rgb,
    pub tree_text: Rgb,
    pub tree_sel: Rgb,
    pub tree_sel_text: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub text_faint: Rgb,
    pub disabled_text: Rgb,
    pub hover: Rgb,
    pub hover_list: Rgb,
    pub selected_inactive: Rgb,
    pub pressed: Rgb,
    pub border: Rgb,
    pub border_strong: Rgb,
    pub line: Rgb,
    pub header_line: Rgb,
    pub accent: Rgb,
    pub accent_text: Rgb,
    pub accent_soft: Rgb,
    pub accent_border: Rgb,
    pub tb_hover_border: Rgb,
    pub scroll_track: Rgb,
    pub scroll_handle: Rgb,
    pub scroll_handle_hover: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_hover_dialog: Rgb,
    pub button_border: Rgb,
    pub button_border_disabled: Rgb,
    pub field: Rgb,
    pub field_border: Rgb,
    pub field_border_focus: Rgb,
    pub field_text: Rgb,
    pub list: Rgb,
    pub chevron: Rgb,
    pub glyph: Rgb,
    pub glyph_off: Rgb,
    pub glyph_blue: Rgb,
    pub glyph_blue_off: Rgb,
    pub glyph_paper: Rgb,
    pub glyph_paper_off: Rgb,
    pub glyph_box: Rgb,
    pub glyph_green: Rgb,
    pub glyph_red: Rgb,
    pub glyph_grey: Rgb,
    pub glyph_grey_off: Rgb,
    pub glyph_mark: Rgb,
    pub usb_ink: Rgb,
    pub box_border: Rgb,
    pub box_bg: Rgb,

    // Status pills (Enabled / Disabled / Warning / Danger)
    pub ok_fg: Rgb,
    pub ok_bg: Rgb,
    pub ok_border: Rgb,
    pub dis_fg: Rgb,
    pub dis_bg: Rgb,
    pub dis_border: Rgb,
    pub warn_fg: Rgb,
    pub warn_bg: Rgb,
    pub warn_border: Rgb,
    pub danger_fg: Rgb,
    pub danger_bg: Rgb,
    pub danger_border: Rgb,

    // Category count badges
    pub badge_fg: Rgb,
    pub badge_bg: Rgb,
    pub badge_border: Rgb,
}

impl Palette {
    pub fn for_mode(mode: ThemeMode, accent_hex: &str) -> Self {
        Self::for_mode_style(mode, accent_hex, should_use_sharp_corners())
    }

    pub fn for_mode_style(mode: ThemeMode, accent_hex: &str, sharp: bool) -> Self {
        let is_light = mode == ThemeMode::Light;
        let mut tok = ModernTokens::from_mode_accent(is_light, accent_hex);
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

        if is_light {
            let ok_bg = modern_mix(card, tok.success, 0.13);
            let ok_fg = ensure_visible_on_bg((0x15, 0x80, 0x3d), ok_bg, 4.5);
            let dis_bg = tok.card2;
            let dis_fg = ensure_visible_on_bg(tok.muted, dis_bg, 4.5);
            let warn_bg = modern_mix(card, tok.warning, 0.14);
            let warn_fg = ensure_visible_on_bg((0x9a, 0x42, 0x06), warn_bg, 4.5);
            let danger_bg = modern_mix(card, tok.danger, 0.11);
            let danger_fg = ensure_visible_on_bg((0xc4, 0x22, 0x22), danger_bg, 4.5);
            let badge_bg = tok.card2;
            let badge_fg = ensure_visible_on_bg(modern_mix(tok.muted, tok.text, 0.20), badge_bg, 4.5);

            Self {
                tok,
                light: true,
                sharp,
                window: tok.canvas,
                chrome: tok.sidebar,
                card,
                card2: tok.card2,
                tree_text: tok.text,
                tree_sel: tok.accent_soft,
                tree_sel_text: tok.text,
                text: tok.text,
                text_dim: tok.muted,
                text_faint: modern_mix(tok.muted, tok.canvas, 0.30),
                disabled_text: modern_mix(tok.muted, tok.canvas, 0.25),
                hover: tok.hover,
                hover_list: tok.hover,
                selected_inactive: tok.card2,
                pressed: modern_mix(tok.hover, accent, 0.18),
                border: tok.border,
                border_strong: tok.border_strong,
                line: tok.border,
                header_line: tok.border,
                accent,
                accent_text: on_accent,
                accent_soft: tok.accent_soft,
                accent_border: modern_mix(tok.border, accent, 0.55),
                tb_hover_border: tok.border_strong,
                scroll_track: tok.sidebar,
                scroll_handle: tok.border_strong,
                scroll_handle_hover: modern_mix(tok.border_strong, tok.text, 0.25),
                button: tok.card2,
                button_hover: tok.hover,
                button_hover_dialog: tok.hover,
                button_border: tok.border_strong,
                button_border_disabled: tok.border,
                field: tok.card,
                field_border: tok.border_strong,
                field_border_focus: accent,
                field_text: tok.text,
                list: tok.card,
                chevron: modern_mix(tok.muted, tok.text, 0.25),
                glyph: (0x38, 0x40, 0x4c),
                glyph_off: (0x9c, 0xa4, 0xb2),
                glyph_blue: (0x00, 0x63, 0xb1),
                glyph_blue_off: (0xb4, 0xbc, 0xc8),
                glyph_paper: tok.card,
                glyph_paper_off: tok.card2,
                glyph_box: (0xdf, 0xe3, 0xec),
                glyph_green: (0x16, 0xa3, 0x4a),
                glyph_red: (0xdc, 0x26, 0x26),
                glyph_grey: (0x6e, 0x76, 0x86),
                glyph_grey_off: (0xc3, 0xca, 0xd8),
                glyph_mark: (0xff, 0xff, 0xff),
                usb_ink: (0x3a, 0x3f, 0x45),
                box_border: tok.border_strong,
                box_bg: tok.card,
                ok_fg,
                ok_bg,
                ok_border: modern_mix(tok.border, ok_fg, 0.45),
                dis_fg,
                dis_bg,
                dis_border: tok.border,
                warn_fg,
                warn_bg,
                warn_border: modern_mix(tok.border, warn_fg, 0.45),
                danger_fg,
                danger_bg,
                danger_border: modern_mix(tok.border, danger_fg, 0.45),
                badge_fg,
                badge_bg,
                badge_border: tok.border,
            }
        } else {
            let ok_bg = modern_mix(card, (0x10, 0xb9, 0x81), 0.16);
            let ok_fg = ensure_visible_on_bg((0x34, 0xd3, 0x99), ok_bg, 4.5);
            let dis_bg = tok.card2;
            let dis_fg = ensure_visible_on_bg(modern_mix(tok.muted, tok.text, 0.22), dis_bg, 4.5);
            let warn_bg = modern_mix(card, tok.warning, 0.18);
            let warn_fg = ensure_visible_on_bg((0xfb, 0xbf, 0x24), warn_bg, 4.5);
            let danger_bg = modern_mix(card, tok.danger, 0.20);
            let danger_fg = ensure_visible_on_bg((0xf8, 0x71, 0x71), danger_bg, 4.5);
            let badge_bg = tok.card2;
            let badge_fg = ensure_visible_on_bg(modern_mix(tok.muted, tok.text, 0.28), badge_bg, 4.5);

            Self {
                tok,
                light: false,
                sharp,
                window: tok.canvas,
                chrome: tok.sidebar,
                card,
                card2: tok.card2,
                tree_text: tok.text,
                tree_sel: tok.accent_soft,
                tree_sel_text: tok.text,
                text: tok.text,
                text_dim: tok.muted,
                text_faint: modern_mix(tok.muted, tok.canvas, 0.30),
                disabled_text: modern_mix(tok.muted, tok.canvas, 0.25),
                hover: tok.hover,
                hover_list: tok.hover,
                selected_inactive: tok.card2,
                pressed: modern_mix(tok.hover, accent, 0.22),
                border: tok.border,
                border_strong: tok.border_strong,
                line: tok.border,
                header_line: tok.border_strong,
                accent,
                accent_text: on_accent,
                accent_soft: tok.accent_soft,
                accent_border: modern_mix(tok.border, accent, 0.65),
                tb_hover_border: tok.border_strong,
                scroll_track: tok.sidebar,
                scroll_handle: tok.border,
                scroll_handle_hover: tok.border_strong,
                button: tok.card2,
                button_hover: tok.hover,
                button_hover_dialog: tok.hover,
                button_border: tok.border_strong,
                button_border_disabled: tok.border,
                field: tok.sidebar,
                field_border: tok.border_strong,
                field_border_focus: accent,
                field_text: tok.text,
                list: tok.card2,
                chevron: modern_mix(tok.muted, tok.text, 0.30),
                glyph: (0xe2, 0xe6, 0xed),
                glyph_off: tok.muted,
                glyph_blue: (0x4c, 0xc2, 0xff),
                glyph_blue_off: (0x5a, 0x64, 0x78),
                glyph_paper: tok.card2,
                glyph_paper_off: tok.sidebar,
                glyph_box: (0x24, 0x2b, 0x3a),
                glyph_green: (0x34, 0xd3, 0x99),
                glyph_red: (0xf8, 0x71, 0x71),
                glyph_grey: (0x9a, 0xa5, 0xb8),
                glyph_grey_off: (0x4a, 0x55, 0x68),
                glyph_mark: (0x12, 0x15, 0x1c),
                usb_ink: (0xc5, 0xca, 0xd1),
                box_border: tok.border_strong,
                box_bg: tok.sidebar,
                ok_fg,
                ok_bg,
                ok_border: modern_mix(tok.border, (0x22, 0xc5, 0x5e), 0.50),
                dis_fg,
                dis_bg,
                dis_border: tok.border,
                warn_fg,
                warn_bg,
                warn_border: modern_mix(tok.border, tok.warning, 0.52),
                danger_fg,
                danger_bg,
                danger_border: modern_mix(tok.border, tok.danger, 0.52),
                badge_fg,
                badge_bg,
                badge_border: tok.border,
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

    /// Elevated Titanium Neon card (rounded or sharp 0-radius).
    pub fn draw_card(&self, surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, scale: f32) {
        if self.sharp {
            let bw = (1.0 * scale).round().max(1.0) as i32;
            surf.fill_rect(x, y, w, h, self.card);
            surf.stroke_rect(x, y, w, h, bw, self.border);
        } else {
            modern_ui::draw_card(surf, x, y, w, h, scale, &self.tok);
        }
    }

    /// Elevated nested sub-card (`card2` surface + `border`).
    pub fn draw_subcard(&self, surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, scale: f32) {
        let bw = (1.0 * scale).round().max(1.0) as i32;
        let r = self.tile_rad(w, h, scale);
        modern_ui::fill_rounded_rect(surf, x, y, w, h, r, self.card2);
        modern_ui::stroke_rounded_rect(surf, x, y, w, h, r, bw, self.border);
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
                let p = Palette::for_mode_style(
                    if light { ThemeMode::Light } else { ThemeMode::Dark },
                    acc,
                    false,
                );
                let r = theme::contrast_ratio_rgb(p.accent, p.window);
                assert!(r >= 3.5, "{acc} light={light}: {r:.2}");
                assert_eq!(p.accent_text, theme::contrast_ink(p.accent), "{acc} light={light}");
            }
        }
    }

    #[test]
    fn status_and_count_badges_meet_contrast_floor() {
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let p = Palette::for_mode_style(mode, "#3898ff", false);
            assert!(theme::contrast_ratio_rgb(p.ok_fg, p.ok_bg) >= 4.5, "{mode:?} ok");
            assert!(theme::contrast_ratio_rgb(p.dis_fg, p.dis_bg) >= 4.5, "{mode:?} dis");
            assert!(theme::contrast_ratio_rgb(p.warn_fg, p.warn_bg) >= 4.5, "{mode:?} warn");
            assert!(theme::contrast_ratio_rgb(p.danger_fg, p.danger_bg) >= 4.5, "{mode:?} danger");
            assert!(theme::contrast_ratio_rgb(p.badge_fg, p.badge_bg) >= 4.5, "{mode:?} badge");
        }
    }
}
