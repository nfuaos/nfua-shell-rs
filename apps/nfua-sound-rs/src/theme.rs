//! Titanium Neon & Classic 0px colour palettes for `nfua-sound-rs` (Dark + Light themes).

use nfua_common_rs::modern_ui::{mix_rgb, ModernTokens};
use nfua_common_rs::theme::{self, ThemeMode, ThemeSnapshot, ThemeTarget, UiStyle};
use nfua_ui::palette::{self as neon_palette};

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub light: bool,
    pub style: UiStyle,
    pub tok: ModernTokens,
    // Core surfaces
    pub canvas: Rgb,
    pub header: Rgb,
    pub card: Rgb,
    pub card_hover: Rgb,
    pub card_sel: Rgb,
    pub surface_alt: Rgb,
    // Borders & hairlines
    pub border: Rgb,
    pub border_strong: Rgb,
    pub line: Rgb,
    // Typography
    pub text: Rgb,
    pub text_muted: Rgb,
    pub text_disabled: Rgb,
    // Brand & semantic accents
    pub accent: Rgb,
    pub accent_ink: Rgb,
    pub accent_hover: Rgb,
    pub accent_soft: Rgb,
    pub emerald: Rgb,
    pub emerald_bg: Rgb,
    pub emerald_border: Rgb,
    pub amber: Rgb,
    pub danger: Rgb,
    pub danger_bg: Rgb,
    pub danger_border: Rgb,
    // Interactive controls
    pub pill_bg: Rgb,
    pub pill_hover: Rgb,
    pub pill_pressed: Rgb,
    pub field: Rgb,
    pub field_border: Rgb,
    pub field_border_hover: Rgb,
    pub slider_track: Rgb,
    pub slider_thumb_ring: Rgb,
    pub vu_track: Rgb,
    // Scrollbars
    pub scroll_track: Rgb,
    pub scroll_handle: Rgb,
    pub scroll_handle_hover: Rgb,
}

impl Palette {
    #[allow(dead_code)]
    pub fn for_mode(light: bool, accent_hex: &str) -> Self {
        Self::for_mode_style(light, accent_hex, theme::effective_ui_style("sound"))
    }

    pub fn for_mode_style(light: bool, accent_hex: &str, style: UiStyle) -> Self {
        let tok = neon_palette::tokens(light, accent_hex);
        let s = neon_palette::surfaces_for_tokens(&tok);

        let accent = tok.accent;
        let accent_ink = tok.accent_ink;
        let accent_hover = if light {
            mix_rgb(accent, (0x00, 0x00, 0x00), 0.12)
        } else {
            mix_rgb(accent, (0xff, 0xff, 0xff), 0.14)
        };
        let accent_soft = tok.accent_soft;

        let card = s.surface;
        let card_sel = mix_rgb(card, accent, if light { 0.09 } else { 0.16 });
        let text_disabled = mix_rgb(s.muted, card, 0.45);

        if light {
            let emerald = theme::ensure_visible_on_bg((0x15, 0x80, 0x3d), card, 4.5);
            let danger = theme::ensure_visible_on_bg((0xdc, 0x26, 0x26), card, 4.5);
            let emerald_bg = mix_rgb(card, emerald, 0.13);
            let danger_bg = mix_rgb(card, danger, 0.12);
            let amber = theme::ensure_visible_on_bg(tok.warning, card, 4.5);
            Self {
                light: true,
                style,
                tok,
                canvas: s.base,
                header: s.header,
                card,
                card_hover: s.hover,
                card_sel,
                surface_alt: s.sidebar,
                border: s.border,
                border_strong: s.border_strong,
                line: s.border,
                text: s.text,
                text_muted: s.muted,
                text_disabled,
                accent,
                accent_ink,
                accent_hover,
                accent_soft,
                emerald,
                emerald_bg,
                emerald_border: mix_rgb(s.border, emerald, 0.48),
                amber,
                danger,
                danger_bg,
                danger_border: mix_rgb(s.border, danger, 0.48),
                pill_bg: s.sidebar,
                pill_hover: s.hover,
                pill_pressed: mix_rgb(s.hover, s.border_strong, 0.35),
                field: card,
                field_border: s.border,
                field_border_hover: s.border_strong,
                slider_track: s.border,
                slider_thumb_ring: card,
                vu_track: mix_rgb(s.sidebar, s.border, 0.40),
                scroll_track: s.base,
                scroll_handle: s.border_strong,
                scroll_handle_hover: s.muted,
            }
        } else {
            let emerald = theme::ensure_visible_on_bg((0x22, 0xc5, 0x5e), card, 4.5);
            let danger = theme::ensure_visible_on_bg((0xef, 0x44, 0x44), card, 4.5);
            Self {
                light: false,
                style,
                tok,
                canvas: s.base,
                header: s.header,
                card,
                card_hover: s.hover,
                card_sel,
                surface_alt: s.sidebar,
                border: s.border,
                border_strong: s.border_strong,
                line: s.border,
                text: s.text,
                text_muted: s.muted,
                text_disabled,
                accent,
                accent_ink,
                accent_hover,
                accent_soft,
                emerald,
                emerald_bg: mix_rgb(card, emerald, 0.16),
                emerald_border: mix_rgb(s.border, emerald, 0.55),
                amber: (0xf5, 0x9e, 0x0b),
                danger,
                danger_bg: mix_rgb(card, danger, 0.18),
                danger_border: mix_rgb(s.border, danger, 0.55),
                pill_bg: s.header,
                pill_hover: s.hover,
                pill_pressed: mix_rgb(s.hover, s.border_strong, 0.35),
                field: s.sidebar,
                field_border: s.border,
                field_border_hover: s.border_strong,
                slider_track: s.border,
                slider_thumb_ring: s.base,
                vu_track: mix_rgb(s.sidebar, s.border, 0.55),
                scroll_track: s.base,
                scroll_handle: s.border,
                scroll_handle_hover: s.border_strong,
            }
        }
    }

    pub fn is_modern(&self) -> bool {
        self.style.is_modern()
    }

    /// Corner radius in physical pixels for a logical radius `r_lpx`: `0` in Classic (`0px` sharp),
    /// scaled and clamped in Modern.
    pub fn radius(&self, r_lpx: i32, w: i32, h: i32, scale: f32) -> i32 {
        if self.style.is_modern() {
            ModernTokens::radius_px(r_lpx, w, h, scale)
        } else {
            0
        }
    }

    /// Corner radius in physical pixels for capsule pills / badges: `0` in Classic, full pill in Modern.
    pub fn pill_radius(&self, w: i32, h: i32, scale: f32) -> i32 {
        self.radius(self.tok.r_pill, w, h, scale)
    }
}

pub fn resolve_light(theme_setting: &str, shell: &ThemeSnapshot) -> bool {
    match theme_setting.trim().to_ascii_lowercase().as_str() {
        "light" => true,
        "dark" => false,
        _ => shell.mode(ThemeTarget::Apps) == ThemeMode::Light,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corner_style_controls_radius_cleanly() {
        let classic = Palette::for_mode_style(false, "#0078d7", UiStyle::Classic);
        let modern = Palette::for_mode_style(false, "#0078d7", UiStyle::Modern);
        assert_eq!(classic.radius(12, 300, 120, 2.0), 0);
        assert_eq!(classic.pill_radius(120, 32, 2.0), 0);
        assert_eq!(modern.radius(12, 300, 120, 2.0), 24);
        assert_eq!(modern.pill_radius(120, 32, 2.0), 16);
    }

    #[test]
    fn dark_and_light_titanium_neon_contrast_holds() {
        for light in [false, true] {
            for acc in ["#0078d7", "#ffd400", "#101010", "#ffffff"] {
                let p = Palette::for_mode_style(light, acc, UiStyle::Modern);
                assert!(theme::contrast_ratio_rgb(p.text, p.card) >= 7.0);
                assert!(theme::contrast_ratio_rgb(p.text_muted, p.card) >= 4.5);
                assert!(theme::contrast_ratio_rgb(p.emerald, p.card) >= 4.5);
                assert!(theme::contrast_ratio_rgb(p.danger, p.card) >= 4.5);
                assert!(theme::contrast_ratio_rgb(p.accent_ink, p.accent) >= 3.0);
            }
        }
    }
}
