//! Official NFUA OS Modern Design Code (**C6 — Titanium Neon** dark + clean light)
//! color palette for Event Viewer, backed by `nfua_common_rs::modern_ui::ModernTokens`.

use nfua_common_rs::modern_ui::{mix_rgb, ModernTokens};
#[cfg(test)]
use nfua_common_rs::modern_ui::ModernPaletteId;
use nfua_common_rs::theme::UiStyle;

pub type Rgb = (u8, u8, u8);

pub const LEVEL_CRITICAL: Rgb = (0xdc, 0x26, 0x26);
pub const LEVEL_CRITICAL_RING: Rgb = (0xff, 0x9a, 0xa2);
pub const LEVEL_ERROR: Rgb = (0xef, 0x44, 0x44);
pub const LEVEL_WARNING: Rgb = (0xf5, 0x9e, 0x0b);
pub const LEVEL_INFO: Rgb = (0x38, 0xbd, 0xf8);

pub const FOLDER_BACK: Rgb = (0xc9, 0x9a, 0x2e);
pub const FOLDER_FRONT: Rgb = (0xf2, 0xc9, 0x4c);
pub const CLOSE_HOVER_RED: Rgb = (0xe8, 0x11, 0x23);

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub tok: ModernTokens,
    pub rounded: bool,
    pub nav: Rgb,
    pub bg: Rgb,
    pub chrome: Rgb,
    pub panel: Rgb,
    pub code_bg: Rgb,
    pub sel_inactive: Rgb,
    pub sel: Rgb,
    pub hover: Rgb,
    pub border: Rgb,
    pub text: Rgb,
    pub dim: Rgb,
    pub grey: Rgb,
    pub disabled: Rgb,
    pub accent: Rgb,
    pub on_accent: Rgb,
    pub track: Rgb,
    pub handle: Rgb,
    pub handle_hover: Rgb,
    pub head_text: Rgb,
    pub head_line_r: Rgb,
    pub head_line_b: Rgb,
    pub head_hover: Rgb,
    pub button: Rgb,
    pub button_border: Rgb,
    pub button_hover: Rgb,
    pub button_hover_border: Rgb,
    pub field: Rgb,
    pub field_border: Rgb,
    pub line: Rgb,
    pub section_hover: Rgb,
    pub section_text: Rgb,
    pub placeholder: Rgb,
    pub glyph: Rgb,
    pub chevron: Rgb,
    pub g_green: Rgb,
    pub g_blue: Rgb,
    pub g_grey: Rgb,
    pub g_yellow: Rgb,
    pub g_log: Rgb,
    pub g_unit: Rgb,
    pub g_saved: Rgb,
    pub doc_edge: Rgb,
    pub doc_fill: Rgb,
    pub screen: Rgb,
}

impl Palette {
    pub fn radius(&self, lpx: i32, w: i32, h: i32, scale: f32) -> i32 {
        if self.rounded {
            ModernTokens::radius_px(lpx, w, h, scale)
        } else {
            0
        }
    }

    #[cfg(test)]
    pub fn for_mode(light: bool, accent_hex: &str) -> Self {
        Self::for_style(light, UiStyle::Modern, accent_hex)
    }

    pub fn for_style(light: bool, style: UiStyle, accent_hex: &str) -> Self {
        Self::from_tokens(ModernTokens::from_mode_accent(light, accent_hex), style)
    }

    pub fn from_tokens(mut tok: ModernTokens, style: UiStyle) -> Self {
        let light = tok.is_light;
        let rounded = style.is_modern();
        if !rounded {
            tok.r_window = 0;
            tok.r_card = 0;
            tok.r_input = 0;
            tok.r_tile = 0;
            tok.r_pill = 0;
        }
        let accent = tok.accent;
        let on_accent = tok.accent_ink;
        let disabled = mix_rgb(tok.muted, tok.card, 0.36);
        let sel_inactive = mix_rgb(tok.card, accent, if light { 0.08 } else { 0.14 });
        let handle_hover = mix_rgb(tok.border_strong, tok.text, 0.25);
        let code_bg = if light {
            tok.card2
        } else {
            mix_rgb(tok.canvas, tok.card, 0.35)
        };

        Self {
            tok,
            rounded,
            nav: tok.sidebar,
            bg: tok.card,
            chrome: tok.canvas,
            panel: tok.card2,
            code_bg,
            sel_inactive,
            sel: tok.accent_soft,
            hover: tok.hover,
            border: tok.border,
            text: tok.text,
            dim: tok.muted,
            grey: tok.border_strong,
            disabled,
            accent,
            on_accent,
            track: tok.card,
            handle: tok.border_strong,
            handle_hover,
            head_text: tok.muted,
            head_line_r: tok.border,
            head_line_b: tok.border,
            head_hover: tok.hover,
            button: tok.card2,
            button_border: tok.border_strong,
            button_hover: tok.hover,
            button_hover_border: accent,
            field: if light { tok.card } else { tok.card2 },
            field_border: tok.border_strong,
            line: tok.border,
            section_hover: tok.hover,
            section_text: tok.muted,
            placeholder: tok.muted,
            glyph: tok.text,
            chevron: tok.muted,
            g_green: tok.success,
            g_blue: accent,
            g_grey: tok.muted,
            g_yellow: tok.warning,
            g_log: if light { (0x02, 0x84, 0xc7) } else { (0x38, 0xbd, 0xf8) },
            g_unit: tok.success,
            g_saved: tok.warning,
            doc_edge: if light { (0x47, 0x55, 0x69) } else { (0xcb, 0xd5, 0xe1) },
            doc_fill: tok.card2,
            screen: tok.accent_soft,
        }
    }

    /// Semantic pill badge & filter chip colors for a severity level (1..=4):
    /// returns `(dot_rgb, badge_bg, badge_border, badge_fg)`.
    pub fn severity_colors(&self, level: u8) -> (Rgb, Rgb, Rgb, Rgb) {
        let base = self.tok.card;
        if self.tok.is_light {
            match level {
                1 => {
                    let dot = (0xb9, 0x1c, 0x1c);
                    (
                        dot,
                        mix_rgb(base, (0xdc, 0x26, 0x26), 0.14),
                        mix_rgb(self.tok.border, dot, 0.50),
                        (0x99, 0x1b, 0x1b),
                    )
                }
                2 => {
                    let dot = (0xdc, 0x26, 0x26);
                    (
                        dot,
                        mix_rgb(base, dot, 0.11),
                        mix_rgb(self.tok.border, dot, 0.45),
                        (0xb9, 0x1c, 0x1c),
                    )
                }
                3 => {
                    let dot = (0xd9, 0x77, 0x06);
                    (
                        dot,
                        mix_rgb(base, (0xf5, 0x9e, 0x0b), 0.15),
                        mix_rgb(self.tok.border, dot, 0.50),
                        (0x92, 0x40, 0x0e),
                    )
                }
                _ => {
                    let dot = (0x02, 0x84, 0xc7);
                    (
                        dot,
                        mix_rgb(base, (0x0e, 0xa5, 0xe9), 0.12),
                        mix_rgb(self.tok.border, dot, 0.45),
                        (0x03, 0x69, 0xa1),
                    )
                }
            }
        } else {
            match level {
                1 => {
                    let dot = (0xf4, 0x3f, 0x5e);
                    (
                        dot,
                        mix_rgb(base, (0xe1, 0x1d, 0x48), 0.25),
                        mix_rgb(self.tok.border, dot, 0.55),
                        (0xff, 0xa8, 0xb8),
                    )
                }
                2 => {
                    let dot = (0xef, 0x44, 0x44);
                    (
                        dot,
                        mix_rgb(base, dot, 0.20),
                        mix_rgb(self.tok.border, dot, 0.50),
                        (0xfc, 0xa5, 0xa5),
                    )
                }
                3 => {
                    let dot = (0xf5, 0x9e, 0x0b);
                    (
                        dot,
                        mix_rgb(base, dot, 0.20),
                        mix_rgb(self.tok.border, dot, 0.50),
                        (0xfc, 0xd3, 0x4d),
                    )
                }
                _ => {
                    let dot = (0x38, 0xbd, 0xf8);
                    (
                        dot,
                        mix_rgb(base, dot, 0.18),
                        mix_rgb(self.tok.border, dot, 0.45),
                        (0x7d, 0xd3, 0xfc),
                    )
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_titanium_neon_and_light_tokens() {
        let dark = Palette::from_tokens(
            ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#3898ff"),
            UiStyle::Modern,
        );
        assert!(!dark.tok.is_light);
        assert_eq!(dark.chrome, (0x06, 0x07, 0x09));
        assert_eq!(dark.nav, (0x0c, 0x0e, 0x13));
        assert_eq!(dark.bg, (0x12, 0x15, 0x1c));
        assert_eq!(dark.panel, (0x1b, 0x20, 0x2b));
        assert_eq!(dark.hover, (0x24, 0x2b, 0x3a));
        assert_eq!(dark.border, (0x2c, 0x34, 0x45));
        assert_eq!(dark.grey, (0x4a, 0x57, 0x72));
        assert_eq!(dark.text, (0xff, 0xff, 0xff));
        assert_eq!(dark.dim, (0x8f, 0x9b, 0xb0));

        let light = Palette::from_tokens(
            ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, true, "#0078d7"),
            UiStyle::Modern,
        );
        assert!(light.tok.is_light);
        assert_eq!(light.chrome, (0xf5, 0xf6, 0xf9));
        assert_eq!(light.nav, (0xef, 0xf1, 0xf6));
        assert_eq!(light.bg, (0xff, 0xff, 0xff));
        assert_eq!(light.panel, (0xf4, 0xf6, 0xfa));
        assert_eq!(light.hover, (0xeb, 0xef, 0xf5));
        assert_eq!(light.border, (0xdf, 0xe3, 0xec));
        assert_eq!(light.grey, (0xc3, 0xca, 0xd8));
        assert_eq!(light.text, (0x17, 0x19, 0x23));
        assert_eq!(light.dim, (0x60, 0x67, 0x7a));
    }

    fn luminance(c: Rgb) -> f64 {
        let ch = |v: u8| {
            let s = f64::from(v) / 255.0;
            if s <= 0.03928 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * ch(c.0) + 0.7152 * ch(c.1) + 0.0722 * ch(c.2)
    }

    fn contrast(a: Rgb, b: Rgb) -> f64 {
        let (la, lb) = (luminance(a), luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    #[test]
    fn test_dark_and_light_text_contrast_is_legible() {
        for light in [false, true] {
            for accent in ["#3898ff", "#0078d7", "#ffd400", "#10b981", "#7c3aed"] {
                let p = Palette::for_mode(light, accent);
                let pairs = [
                    ("text/bg", p.text, p.bg, 7.0),
                    ("text/nav", p.text, p.nav, 7.0),
                    ("text/panel", p.text, p.panel, 7.0),
                    ("text/sel", p.text, p.sel, 4.5),
                    ("text/hover", p.text, p.hover, 4.5),
                    ("dim/bg", p.dim, p.bg, 4.5),
                    ("dim/chrome", p.head_text, p.chrome, 4.5),
                    ("placeholder/field", p.placeholder, p.field, 4.5),
                    // Ink on accent comes from `nfua-common-rs` tokens and is only used for
                    // short bold labels (WCAG large-text floor).
                    ("on_accent/accent", p.on_accent, p.accent, 3.0),
                ];
                for (name, fg, bg, min) in pairs {
                    let c = contrast(fg, bg);
                    assert!(c >= min, "light={light} accent={accent} {name}: {c:.2} < {min}");
                }
                for lvl in 1..=4u8 {
                    let (_, badge_bg, _, badge_fg) = p.severity_colors(lvl);
                    let c = contrast(badge_fg, badge_bg);
                    assert!(c >= 4.5, "light={light} severity {lvl} badge: {c:.2}");
                }
                assert!(contrast(p.text, p.code_bg) >= 7.0, "light={light} code_bg contrast");
            }
        }
    }

    #[test]
    fn test_corner_style_rounded_and_sharp() {
        let rounded = Palette::for_style(false, UiStyle::Modern, "#3898ff");
        let sharp = Palette::for_style(false, UiStyle::Classic, "#3898ff");
        assert!(rounded.rounded);
        assert!(!sharp.rounded);
        assert!(rounded.radius(12, 400, 200, 2.0) > 0);
        assert_eq!(sharp.radius(12, 400, 200, 2.0), 0);
        assert_eq!(sharp.tok.r_card, 0);
        assert_eq!(sharp.tok.r_pill, 0);
        assert_eq!(sharp.tok.r_input, 0);
    }
}
