//! Official NFUA OS Modern Design Code (**C6 — Titanium Neon** dark + clean light surfaces)
//! color palette for `nfua-network-rs`, powered by `nfua_common_rs::modern_ui::ModernTokens`
//! and `nfua_common_rs::theme::ensure_visible_on_bg`.

use nfua_common_rs::modern_ui::{mix_rgb, ModernTokens};
use nfua_common_rs::theme::{self, ensure_visible_on_bg, ThemeTarget};
#[cfg(test)]
use nfua_common_rs::theme::{ThemeMode, ThemeSnapshot};

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy)]
pub struct NetPalette {
    pub tok: ModernTokens,
    pub light: bool,
    pub dialog: Rgb,
    pub page: Rgb,
    pub page_text: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub text_disabled: Rgb,
    pub nav: Rgb,
    pub nav_sel: Rgb,
    pub nav_bar: Rgb,
    pub nav_icon_active: Rgb,
    pub card: Rgb,
    pub card2: Rgb,
    pub border: Rgb,
    pub border_strong: Rgb,
    pub input_bg: Rgb,
    pub input_border: Rgb,
    pub accent: Rgb,
    pub accent_ink: Rgb,
    pub accent_hover: Rgb,
    pub link: Rgb,
    pub red: Rgb,
    pub red_bg: Rgb,
    pub red_line: Rgb,
    pub yellow: Rgb,
    pub yellow_bg: Rgb,
    pub yellow_line: Rgb,
    pub green: Rgb,
    pub green_bg: Rgb,
    pub green_line: Rgb,
    pub error_text: Rgb,
    pub warn_text: Rgb,
    pub tile_sel: Rgb,
    pub tile_sel_line: Rgb,
    pub hover_list: Rgb,
    pub scroll_thumb: Rgb,
    pub scroll_thumb_hover: Rgb,
}

impl NetPalette {
    /// Build palette directly from `ModernTokens`.
    pub fn from_tokens(tok: ModernTokens) -> Self {
        let light = tok.is_light;
        let accent = ensure_visible_on_bg(tok.accent, tok.card, 3.5);
        let accent_ink = tok.accent_ink;
        let accent_hover = if light {
            mix_rgb(accent, (0, 0, 0), 0.10)
        } else {
            mix_rgb(accent, (255, 255, 255), 0.14)
        };
        let nav_bar = ensure_visible_on_bg(accent, tok.accent_soft, 3.5);
        let nav_icon_active = ensure_visible_on_bg(accent, tok.accent_soft, 3.5);
        let link = ensure_visible_on_bg(accent, tok.card, 4.5);
        let error_text = ensure_visible_on_bg(tok.danger, tok.card, 4.5);
        let warn_text = ensure_visible_on_bg(tok.warning, tok.card, 4.5);
        let text_disabled = mix_rgb(tok.muted, tok.card, if light { 0.42 } else { 0.45 });
        let scroll_thumb_hover = mix_rgb(tok.border_strong, tok.text, 0.28);

        let red_bg = mix_rgb(tok.card, tok.danger, if light { 0.08 } else { 0.16 });
        let red_line = mix_rgb(tok.border, tok.danger, if light { 0.48 } else { 0.58 });
        let yellow_bg = mix_rgb(tok.card, tok.warning, if light { 0.11 } else { 0.15 });
        let yellow_line = mix_rgb(tok.border, tok.warning, if light { 0.48 } else { 0.55 });
        let green_bg = mix_rgb(tok.card, tok.success, if light { 0.11 } else { 0.17 });
        let green_line = mix_rgb(tok.border, tok.success, if light { 0.42 } else { 0.52 });

        Self {
            tok,
            light,
            dialog: tok.canvas,
            page: tok.canvas,
            page_text: tok.text,
            text: tok.text,
            text_dim: tok.muted,
            text_disabled,
            nav: tok.sidebar,
            nav_sel: tok.accent_soft,
            nav_bar,
            nav_icon_active,
            card: tok.card,
            card2: tok.card2,
            border: tok.border,
            border_strong: tok.border_strong,
            input_bg: if light { tok.card } else { tok.card2 },
            input_border: if light { tok.border_strong } else { tok.border },
            accent,
            accent_ink,
            accent_hover,
            link,
            red: tok.danger,
            red_bg,
            red_line,
            yellow: tok.warning,
            yellow_bg,
            yellow_line,
            green: tok.success,
            green_bg,
            green_line,
            error_text,
            warn_text,
            tile_sel: tok.accent_soft,
            tile_sel_line: accent,
            hover_list: tok.hover,
            scroll_thumb: tok.border_strong,
            scroll_thumb_hover,
        }
    }

    /// Build palette from live `ModernTokens::current(ThemeTarget::Apps)`.
    pub fn current() -> Self {
        Self::from_tokens(ModernTokens::current(ThemeTarget::Apps))
    }

    /// Resolve palette honoring an optional CLI theme override (`"light"` | `"dark"` | `"follow"`).
    pub fn resolve(pin: Option<&str>) -> Self {
        match pin {
            Some("light") => {
                let snap = theme::current_theme();
                Self::from_tokens(ModernTokens::from_mode_accent(true, &snap.accent))
            }
            Some("dark") => {
                let snap = theme::current_theme();
                Self::from_tokens(ModernTokens::from_mode_accent(false, &snap.accent))
            }
            _ => Self::current(),
        }
    }

    /// Build palette from a `ThemeSnapshot` (used in tests and explicit snapshot transitions).
    #[cfg(test)]
    pub fn from_snapshot(snap: &ThemeSnapshot) -> Self {
        let light = snap.mode(ThemeTarget::Apps) == ThemeMode::Light;
        Self::from_tokens(ModernTokens::from_mode_accent(light, &snap.accent))
    }
}

pub fn rgb_hex(c: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", c.0, c.1, c.2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::modern_ui::ModernPaletteId;

    #[test]
    fn test_c6_titanium_neon_and_light_tokens() {
        let dark = NetPalette::from_tokens(ModernTokens::for_palette(
            ModernPaletteId::TitaniumNeon,
            false,
            "#3898ff",
        ));
        let light = NetPalette::from_tokens(ModernTokens::for_palette(
            ModernPaletteId::TitaniumNeon,
            true,
            "#0078d7",
        ));
        assert!(!dark.light);
        assert!(light.light);
        assert_eq!(dark.page, (0x06, 0x07, 0x09));
        assert_eq!(dark.nav, (0x0c, 0x0e, 0x13));
        assert_eq!(dark.card, (0x12, 0x15, 0x1c));
        assert_eq!(light.page, (0xf5, 0xf6, 0xf9));
        assert_eq!(light.nav, (0xef, 0xf1, 0xf6));
        assert_eq!(light.card, (0xff, 0xff, 0xff));

        // Near-black accent must auto-lift for legibility on dark surfaces
        let lifted = NetPalette::from_tokens(ModernTokens::for_palette(
            ModernPaletteId::TitaniumNeon,
            false,
            "#0a0a0a",
        ));
        assert_ne!(lifted.accent, (0x0a, 0x0a, 0x0a));
        assert_ne!(lifted.nav_icon_active, (0x0a, 0x0a, 0x0a));
    }
}
