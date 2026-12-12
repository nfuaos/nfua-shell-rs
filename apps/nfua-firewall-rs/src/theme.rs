//! Color palettes and typography helpers using the official NFUA OS Modern Design Code
//! (**C6 — Titanium Neon** dark + clean light surfaces) via `nfua_common_rs::modern_ui::ModernTokens`,
//! following `~/.config/nfua/shell/theme.json`.

use nfua_common_rs::modern_ui::{mix_rgb, ModernTokens};
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget, UiStyle};

pub type Rgb = (u8, u8, u8);

/// Corner rounding preference synced with the shell's `ui_style` (`Classic` -> Sharp, `Modern` -> Rounded).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CornerStyle {
    Sharp,
    Rounded,
}

impl CornerStyle {
    pub fn from_ui_style(style: UiStyle) -> Self {
        match style {
            UiStyle::Classic => Self::Sharp,
            UiStyle::Modern => Self::Rounded,
        }
    }

    #[inline]
    pub fn is_rounded(self) -> bool {
        matches!(self, Self::Rounded)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub tok: ModernTokens,
    pub corner_style: CornerStyle,
    pub is_light: bool,
    pub accent: Rgb,
    pub accent_hover: Rgb,
    // Base / window colors
    pub window: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub line: Rgb,
    pub border: Rgb,
    pub field: Rgb,
    pub field_text: Rgb,
    pub field_border: Rgb,
    pub field_border_focus: Rgb,
    pub dialog: Rgb,
    pub dialog_strip: Rgb,
    pub dialog_strip_line: Rgb,
    pub header_line: Rgb,
    // Semantic & glyph colors
    pub glyph: Rgb,
    pub glyph_dim: Rgb,
    pub paper: Rgb,
    pub paper_line: Rgb,
    pub blue: Rgb,
    pub green: Rgb,
    pub red: Rgb,
    pub yellow: Rgb,
    pub disabled_text: Rgb,
    pub link: Rgb,
    pub link_hover: Rgb,
    pub shield_blue: Rgb,
    pub brick: Rgb,
    pub brick_line: Rgb,
    pub globe: Rgb,
    pub globe_land: Rgb,
    // Overview / main window surfaces
    pub cp_page: Rgb,
    pub cp_nav: Rgb,
    pub cp_nav_line: Rgb,
    pub cp_head: Rgb,
    pub cp_text: Rgb,
    pub cp_dim: Rgb,
    pub cp_off_bar: Rgb,
    pub cp_warn_bg: Rgb,
    pub cp_warn_line: Rgb,
    pub cp_busy_bg: Rgb,
    pub cp_busy_line: Rgb,
    // Scrollbar
    pub scroll_track: Rgb,
    pub scroll_thumb: Rgb,
    pub scroll_thumb_hover: Rgb,
}

impl Palette {
    #[allow(dead_code)]
    pub fn from_mode(light: bool, accent_hex: &str) -> Self {
        Self::from_mode_with_corners(light, accent_hex, CornerStyle::Rounded)
    }

    pub fn from_mode_with_corners(light: bool, accent_hex: &str, corner_style: CornerStyle) -> Self {
        let tok = ModernTokens::from_mode_accent(light, accent_hex);
        Self::from_tokens_with_corners(tok, corner_style)
    }

    pub fn from_tokens_with_corners(mut tok: ModernTokens, corner_style: CornerStyle) -> Self {
        let light = tok.is_light;
        if !corner_style.is_rounded() {
            tok.r_window = 0;
            tok.r_card = 0;
            tok.r_input = 0;
            tok.r_tile = 0;
            tok.r_pill = 0;
        }
        let accent = tok.accent;
        let accent_hover = if light {
            mix_rgb(accent, (0, 0, 0), 0.10)
        } else {
            lighten(accent, 20)
        };
        let disabled_text = mix_rgb(tok.muted, tok.card, 0.32);
        let scroll_thumb_hover = mix_rgb(tok.border_strong, tok.text, 0.28);

        if light {
            Self {
                tok,
                corner_style,
                is_light: true,
                accent,
                accent_hover,
                window: tok.canvas,
                text: tok.text,
                text_dim: tok.muted,
                line: tok.border,
                border: tok.border,
                field: tok.card,
                field_text: tok.text,
                field_border: tok.border_strong,
                field_border_focus: accent,
                dialog: tok.canvas,
                dialog_strip: tok.sidebar,
                dialog_strip_line: tok.border,
                header_line: tok.border,
                glyph: tok.text,
                glyph_dim: tok.muted,
                paper: tok.card,
                paper_line: tok.border_strong,
                blue: accent,
                green: tok.success,
                red: tok.danger,
                yellow: tok.warning,
                disabled_text,
                link: theme::ensure_visible_on_bg(accent, tok.card2, 4.5),
                link_hover: theme::ensure_visible_on_bg(accent_hover, tok.card2, 4.5),
                shield_blue: (0x25, 0x63, 0xeb),
                brick: (0xc4, 0x60, 0x2f),
                brick_line: (0x7a, 0x34, 0x18),
                globe: (0x25, 0x89, 0xd8),
                globe_land: tok.success,
                cp_page: tok.canvas,
                cp_nav: tok.sidebar,
                cp_nav_line: tok.border,
                cp_head: tok.text,
                cp_text: tok.text,
                cp_dim: tok.muted,
                cp_off_bar: mix_rgb(tok.card, tok.warning, 0.08),
                cp_warn_bg: mix_rgb(tok.card, tok.warning, 0.12),
                cp_warn_line: mix_rgb(tok.border, tok.warning, 0.50),
                cp_busy_bg: tok.accent_soft,
                cp_busy_line: accent,
                scroll_track: tok.sidebar,
                scroll_thumb: tok.border_strong,
                scroll_thumb_hover,
            }
        } else {
            Self {
                tok,
                corner_style,
                is_light: false,
                accent,
                accent_hover,
                window: tok.canvas,
                text: tok.text,
                text_dim: tok.muted,
                line: tok.border,
                border: tok.border,
                field: tok.card2,
                field_text: tok.text,
                field_border: tok.border,
                field_border_focus: accent,
                dialog: tok.canvas,
                dialog_strip: tok.sidebar,
                dialog_strip_line: tok.border,
                header_line: tok.border,
                glyph: tok.text,
                glyph_dim: tok.muted,
                paper: tok.card2,
                paper_line: tok.border_strong,
                blue: accent,
                green: tok.success,
                red: tok.danger,
                yellow: tok.warning,
                disabled_text,
                link: theme::ensure_visible_on_bg(accent, tok.card2, 4.5),
                link_hover: theme::ensure_visible_on_bg(accent_hover, tok.card2, 4.5),
                shield_blue: (0x38, 0x98, 0xff),
                brick: (0xc4, 0x64, 0x38),
                brick_line: (0x7a, 0x34, 0x18),
                globe: (0x38, 0x98, 0xff),
                globe_land: tok.success,
                cp_page: tok.canvas,
                cp_nav: tok.sidebar,
                cp_nav_line: tok.border,
                cp_head: tok.text,
                cp_text: tok.text,
                cp_dim: tok.muted,
                cp_off_bar: mix_rgb(tok.card, tok.warning, 0.10),
                cp_warn_bg: mix_rgb(tok.card, tok.warning, 0.14),
                cp_warn_line: mix_rgb(tok.border, tok.warning, 0.55),
                cp_busy_bg: tok.accent_soft,
                cp_busy_line: accent,
                scroll_track: tok.sidebar,
                scroll_thumb: tok.border_strong,
                scroll_thumb_hover,
            }
        }
    }

    pub fn resolve(pin: &str) -> Self {
        let snap = theme::current_theme();
        let is_light = match pin {
            "light" => true,
            "dark" => false,
            _ => snap.mode(ThemeTarget::Apps) == ThemeMode::Light,
        };
        let corners = CornerStyle::from_ui_style(theme::effective_ui_style(crate::model::APP_NAME));
        Self::from_mode_with_corners(is_light, &snap.accent, corners)
    }

    #[inline]
    pub fn radius(&self, r_lpx: i32, w: i32, h: i32, scale: f32) -> i32 {
        if self.corner_style.is_rounded() {
            ModernTokens::radius_px(r_lpx, w, h, scale)
        } else {
            0
        }
    }

    #[inline]
    pub fn pill_radius(&self, w: i32, h: i32, scale: f32) -> i32 {
        if self.corner_style.is_rounded() {
            ModernTokens::radius_px(999, w, h, scale)
        } else {
            0
        }
    }
}

pub fn lighten(rgb: Rgb, delta: i32) -> Rgb {
    (
        (rgb.0 as i32 + delta).clamp(0, 255) as u8,
        (rgb.1 as i32 + delta).clamp(0, 255) as u8,
        (rgb.2 as i32 + delta).clamp(0, 255) as u8,
    )
}

pub fn darken(rgb: Rgb, factor: f32) -> Rgb {
    (
        (rgb.0 as f32 * factor).round().clamp(0.0, 255.0) as u8,
        (rgb.1 as f32 * factor).round().clamp(0.0, 255.0) as u8,
        (rgb.2 as f32 * factor).round().clamp(0.0, 255.0) as u8,
    )
}

#[inline]
pub fn px(v: i32, scale: f32) -> i32 {
    (v as f32 * scale).round() as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_palettes_distinct_and_readable() {
        use nfua_common_rs::modern_ui::ModernPaletteId;
        let dark = Palette::from_tokens_with_corners(
            ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#0078d7"),
            CornerStyle::Rounded,
        );
        let light = Palette::from_tokens_with_corners(
            ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, true, "#0078d7"),
            CornerStyle::Rounded,
        );
        assert!(!dark.is_light);
        assert!(light.is_light);
        // C6 — Titanium Neon dark tokens
        assert_eq!(dark.cp_page, (0x06, 0x07, 0x09));
        assert_eq!(dark.cp_nav, (0x0c, 0x0e, 0x13));
        assert_eq!(dark.tok.card, (0x12, 0x15, 0x1c));
        assert_eq!(dark.cp_head, (0xff, 0xff, 0xff));
        // Clean light tokens
        assert_eq!(light.cp_page, (0xf5, 0xf6, 0xf9));
        assert_eq!(light.cp_nav, (0xef, 0xf1, 0xf6));
        assert_eq!(light.tok.card, (0xff, 0xff, 0xff));
        assert_eq!(light.cp_head, (0x17, 0x19, 0x23));
        assert_eq!(px(24, 2.0), 48);
    }
}
