//! NFUA OS Modern Design Code (**C6 — Titanium Neon** dark + clean light surfaces)
//! palette for NFUA Phone Link, driven by `nfua_common_rs::modern_ui::ModernTokens`
//! with live `theme.json` + `NFUA_SHELL_THEME` detection.

use std::env;

use nfua_common_rs::modern_ui::{mix_rgb, ModernTokens};
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget};

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub light: bool,
    pub tok: ModernTokens,
    pub text_disabled: Rgb,
    pub accent_hover: Rgb,
    pub accent_pressed: Rgb,
    pub button_pressed: Rgb,
    pub field_bg: Rgb,
    pub field_disabled_bg: Rgb,
    pub key_bg: Rgb,
    pub key_border: Rgb,
    pub success_bg: Rgb,
    pub success_border: Rgb,
    pub warning_bg: Rgb,
    pub warning_border: Rgb,
    pub danger_bg: Rgb,
    pub danger_border: Rgb,
}

impl Palette {
    pub fn from_mode(light: bool, accent_hex: &str) -> Self {
        let tok = ModernTokens::from_mode_accent(light, accent_hex);
        let text_disabled = mix_rgb(tok.muted, tok.card, 0.35);
        let accent_hover = if light {
            mix_rgb(tok.accent, (0, 0, 0), 0.10)
        } else {
            mix_rgb(tok.accent, (255, 255, 255), 0.16)
        };
        let accent_pressed = if light {
            mix_rgb(tok.accent, (0, 0, 0), 0.22)
        } else {
            mix_rgb(tok.accent, (0, 0, 0), 0.16)
        };
        let button_pressed = mix_rgb(tok.hover, tok.accent, if light { 0.16 } else { 0.24 });
        let field_bg = if light { tok.card } else { tok.canvas };
        let field_disabled_bg = if light {
            tok.card2
        } else {
            mix_rgb(tok.canvas, tok.card, 0.50)
        };
        let key_bg = mix_rgb(tok.card2, tok.accent, if light { 0.12 } else { 0.20 });
        let key_border = mix_rgb(tok.border_strong, tok.accent, 0.55);
        let success_bg = mix_rgb(tok.card, tok.success, if light { 0.12 } else { 0.18 });
        let success_border = mix_rgb(tok.border, tok.success, if light { 0.42 } else { 0.52 });
        let warning_bg = mix_rgb(tok.card, tok.warning, if light { 0.14 } else { 0.18 });
        let warning_border = mix_rgb(tok.border, tok.warning, if light { 0.45 } else { 0.52 });
        let danger_bg = mix_rgb(tok.card, tok.danger, if light { 0.12 } else { 0.20 });
        let danger_border = mix_rgb(tok.border, tok.danger, if light { 0.42 } else { 0.52 });

        Self {
            light,
            tok,
            text_disabled,
            accent_hover,
            accent_pressed,
            button_pressed,
            field_bg,
            field_disabled_bg,
            key_bg,
            key_border,
            success_bg,
            success_border,
            warning_bg,
            warning_border,
            danger_bg,
            danger_border,
        }
    }

    pub fn load_now() -> Self {
        let snap = theme::current_theme();
        let mode = env::var("NFUA_SHELL_THEME")
            .ok()
            .and_then(|s| ThemeMode::from_str_opt(&s))
            .unwrap_or_else(|| snap.mode(ThemeTarget::Apps));
        Self::from_mode(mode == ThemeMode::Light, &snap.accent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_palette_c6_titanium_neon_and_light_tokens() {
        let dark = Palette::from_mode(false, "#3898ff");
        assert!(!dark.light);
        assert_eq!(dark.tok.canvas, (0x06, 0x07, 0x09));
        assert_eq!(dark.tok.sidebar, (0x0c, 0x0e, 0x13));
        assert_eq!(dark.tok.card, (0x12, 0x15, 0x1c));
        assert_eq!(dark.tok.card2, (0x1b, 0x20, 0x2b));
        assert_eq!(dark.tok.hover, (0x24, 0x2b, 0x3a));
        assert_eq!(dark.tok.border, (0x2c, 0x34, 0x45));
        assert_eq!(dark.tok.border_strong, (0x4a, 0x57, 0x72));
        assert_eq!(dark.tok.text, (0xff, 0xff, 0xff));
        assert_eq!(dark.tok.muted, (0x8f, 0x9b, 0xb0));

        let light = Palette::from_mode(true, "#0078d7");
        assert!(light.light);
        assert_eq!(light.tok.canvas, (0xf5, 0xf6, 0xf9));
        assert_eq!(light.tok.sidebar, (0xef, 0xf1, 0xf6));
        assert_eq!(light.tok.card, (0xff, 0xff, 0xff));
        assert_eq!(light.tok.card2, (0xf4, 0xf6, 0xfa));
        assert_eq!(light.tok.hover, (0xeb, 0xef, 0xf5));
        assert_eq!(light.tok.border, (0xdf, 0xe3, 0xec));
        assert_eq!(light.tok.border_strong, (0xc3, 0xca, 0xd8));
        assert_eq!(light.tok.text, (0x17, 0x19, 0x23));
        assert_eq!(light.tok.muted, (0x60, 0x67, 0x7a));
    }
}
