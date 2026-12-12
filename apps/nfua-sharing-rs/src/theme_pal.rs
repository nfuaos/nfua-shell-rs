//! Modern NFUA Settings dark & light palettes for `nfua-sharing-rs`.

use nfua_common_rs::modern_ui::{self, mix_rgb, ModernPaletteId, ModernTokens};
use nfua_common_rs::theme::{self, ThemeMode, ThemeSnapshot, ThemeTarget, UiStyle};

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

fn adjust_rgb(c: Rgb, delta: i16) -> Rgb {
    (
        (c.0 as i16 + delta).clamp(0, 255) as u8,
        (c.1 as i16 + delta).clamp(0, 255) as u8,
        (c.2 as i16 + delta).clamp(0, 255) as u8,
    )
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub light: bool,
    pub corner_style: CornerStyle,
    pub accent: Rgb,
    pub accent_hover: Rgb,
    pub accent_pressed: Rgb,
    pub accent_ink: Rgb,
    pub page: Rgb,
    pub frame: Rgb,
    pub card_bg: Rgb,
    pub card_sub: Rgb,
    pub card_border: Rgb,
    pub divider: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub disabled_text: Rgb,
    pub head: Rgb,
    pub link: Rgb,
    pub link_hover: Rgb,
    pub dim: Rgb,
    pub border: Rgb,
    pub group_line: Rgb,
    pub dialog_strip_line: Rgb,
    pub field: Rgb,
    pub field_text: Rgb,
    pub field_border: Rgb,
    pub field_border_hover: Rgb,
    pub field_border_focus: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_pressed: Rgb,
    pub button_border: Rgb,
    pub button_disabled: Rgb,
    pub button_border_disabled: Rgb,
    pub warn_bg: Rgb,
    pub warn_line: Rgb,
    pub warn_text: Rgb,
    pub info_bg: Rgb,
    pub info_line: Rgb,
    pub ok_bg: Rgb,
    pub ok_fg: Rgb,
    pub ok_border: Rgb,
    pub off_bg: Rgb,
    pub off_fg: Rgb,
    pub off_border: Rgb,
    pub danger_bg: Rgb,
    pub danger_fg: Rgb,
    pub danger_border: Rgb,
    pub badge_bg: Rgb,
    pub badge_fg: Rgb,
    pub badge_border: Rgb,
    pub toggle_off: Rgb,
    pub toggle_off_hover: Rgb,
    pub toggle_off_knob: Rgb,
    pub table: Rgb,
    pub table_head: Rgb,
    pub hover_list: Rgb,
    pub row_sel: Rgb,
    pub row_sel_text: Rgb,
    pub folder: Rgb,
    pub folder_dark: Rgb,
    pub folder_back: Rgb,
    pub person: Rgb,
    pub person_dark: Rgb,
    pub shield_blue: Rgb,
    pub cp_page: Rgb,
    pub cp_head: Rgb,
    pub cp_text: Rgb,
    pub cp_dim: Rgb,
    pub cp_addr_line: Rgb,
    pub cp_strip: Rgb,
    pub scrollbar_track: Rgb,
    pub scrollbar_thumb: Rgb,
    pub scrollbar_thumb_hover: Rgb,
    pub indicator_bg: Rgb,
    pub indicator_border: Rgb,
    pub indicator_disabled_bg: Rgb,
    pub indicator_disabled_border: Rgb,
}

impl Palette {
    #[allow(dead_code)]
    pub fn for_mode(light: bool, accent_hex: &str) -> Self {
        Self::for_mode_with_corners(light, accent_hex, CornerStyle::Rounded)
    }

    pub fn for_mode_with_corners(light: bool, accent_hex: &str, corner_style: CornerStyle) -> Self {
        let tok = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, light, accent_hex);
        Self::from_tokens(tok, corner_style)
    }

    pub fn from_tokens(tok: ModernTokens, corner_style: CornerStyle) -> Self {
        let light = tok.is_light;
        let accent = tok.accent;
        let accent_hover = adjust_rgb(accent, if light { -14 } else { 18 });
        let accent_pressed = adjust_rgb(accent, if light { -28 } else { -16 });
        let accent_ink = tok.accent_ink;
        let toggle_off_knob = modern_ui::toggle_off_knob(&tok);
        let pill_fg = |fg: Rgb, bg: Rgb, card: Rgb| -> Rgb {
            let mut c = theme::ensure_visible_on_bg(fg, bg, 4.5);
            if theme::contrast_ratio_rgb(c, card) < 4.5 {
                c = theme::ensure_visible_on_bg(c, card, 4.5);
            }
            c
        };
        if light {
            let ok_bg = mix_rgb(tok.card, tok.success, 0.14);
            let off_bg = tok.card2;
            let danger_bg = mix_rgb(tok.card, tok.danger, 0.12);
            let badge_bg = tok.accent_soft;
            Self {
                light: true,
                corner_style,
                accent,
                accent_hover,
                accent_pressed,
                accent_ink,
                page: tok.canvas,
                frame: tok.card,
                card_bg: tok.card,
                card_sub: tok.card2,
                card_border: tok.border,
                divider: mix_rgb(tok.border, tok.card, 0.35),
                text: tok.text,
                text_dim: tok.muted,
                disabled_text: mix_rgb(tok.muted, tok.card, 0.38),
                head: tok.text,
                link: theme::ensure_visible_on_bg(accent, tok.card, 4.5),
                link_hover: theme::ensure_visible_on_bg(accent_hover, tok.card, 4.5),
                dim: tok.muted,
                border: tok.border,
                group_line: tok.border,
                dialog_strip_line: tok.border,
                field: tok.card,
                field_text: tok.text,
                field_border: tok.border_strong,
                field_border_hover: mix_rgb(tok.border_strong, tok.text, 0.35),
                field_border_focus: accent,
                button: tok.card2,
                button_hover: tok.hover,
                button_pressed: mix_rgb(tok.hover, tok.border_strong, 0.35),
                button_border: tok.border_strong,
                button_disabled: tok.sidebar,
                button_border_disabled: tok.border,
                warn_bg: mix_rgb(tok.card, tok.danger, 0.10),
                warn_line: tok.danger,
                warn_text: tok.text,
                info_bg: mix_rgb(tok.card, tok.warning, 0.14),
                info_line: tok.warning,
                ok_bg,
                ok_fg: pill_fg((0x15, 0x7a, 0x3d), ok_bg, tok.card),
                ok_border: mix_rgb(tok.border, tok.success, 0.45),
                off_bg,
                off_fg: theme::ensure_visible_on_bg(tok.muted, off_bg, 4.5),
                off_border: tok.border,
                danger_bg,
                danger_fg: pill_fg((0xc4, 0x1e, 0x2b), danger_bg, tok.card),
                danger_border: mix_rgb(tok.border, tok.danger, 0.45),
                badge_bg,
                badge_fg: theme::ensure_visible_on_bg(accent, badge_bg, 4.5),
                badge_border: mix_rgb(tok.border, accent, 0.40),
                toggle_off: tok.border_strong,
                toggle_off_hover: mix_rgb(tok.border_strong, tok.text, 0.14),
                toggle_off_knob,
                table: tok.card,
                table_head: tok.card2,
                hover_list: tok.hover,
                row_sel: tok.accent_soft,
                row_sel_text: tok.text,
                folder: (0xf2, 0xc9, 0x4c),
                folder_dark: (0xc9, 0x9a, 0x1e),
                folder_back: (0xdc, 0xae, 0x32),
                person: (0x5b, 0x8f, 0xd6),
                person_dark: (0x2a, 0x5b, 0xa8),
                shield_blue: (0x2a, 0x62, 0xc9),
                cp_page: tok.canvas,
                cp_head: tok.text,
                cp_text: tok.text,
                cp_dim: tok.muted,
                cp_addr_line: tok.border,
                cp_strip: tok.sidebar,
                scrollbar_track: tok.sidebar,
                scrollbar_thumb: tok.border_strong,
                scrollbar_thumb_hover: tok.muted,
                indicator_bg: tok.card,
                indicator_border: tok.muted,
                indicator_disabled_bg: tok.sidebar,
                indicator_disabled_border: tok.border,
            }
        } else {
            let ok_bg = mix_rgb(tok.card, tok.success, 0.16);
            let off_bg = tok.card2;
            let danger_bg = mix_rgb(tok.card, tok.danger, 0.18);
            let badge_bg = tok.accent_soft;
            Self {
                light: false,
                corner_style,
                accent,
                accent_hover,
                accent_pressed,
                accent_ink,
                page: tok.canvas,
                frame: tok.sidebar,
                card_bg: tok.card,
                card_sub: tok.card2,
                card_border: tok.border,
                divider: tok.border,
                text: tok.text,
                text_dim: tok.muted,
                disabled_text: mix_rgb(tok.muted, tok.card, 0.36),
                head: tok.text,
                link: theme::ensure_visible_on_bg(accent, tok.card, 4.5),
                link_hover: theme::ensure_visible_on_bg(accent_hover, tok.card, 4.5),
                dim: tok.muted,
                border: tok.border,
                group_line: tok.border,
                dialog_strip_line: tok.border,
                field: tok.sidebar,
                field_text: tok.text,
                field_border: tok.border,
                field_border_hover: tok.border_strong,
                field_border_focus: accent,
                button: tok.card2,
                button_hover: tok.hover,
                button_pressed: tok.card,
                button_border: tok.border_strong,
                button_disabled: tok.sidebar,
                button_border_disabled: tok.border,
                warn_bg: mix_rgb(tok.card, tok.danger, 0.18),
                warn_line: tok.danger,
                warn_text: tok.text,
                info_bg: mix_rgb(tok.card, tok.warning, 0.18),
                info_line: tok.warning,
                ok_bg,
                ok_fg: pill_fg(tok.success, ok_bg, tok.card),
                ok_border: mix_rgb(tok.border, tok.success, 0.45),
                off_bg,
                off_fg: theme::ensure_visible_on_bg(tok.muted, off_bg, 4.5),
                off_border: tok.border,
                danger_bg,
                danger_fg: pill_fg(tok.danger, danger_bg, tok.card),
                danger_border: mix_rgb(tok.border, tok.danger, 0.45),
                badge_bg,
                badge_fg: theme::ensure_visible_on_bg(accent, badge_bg, 4.5),
                badge_border: mix_rgb(tok.border, accent, 0.40),
                toggle_off: tok.border_strong,
                toggle_off_hover: mix_rgb(tok.border_strong, tok.text, 0.14),
                toggle_off_knob,
                table: tok.card,
                table_head: tok.sidebar,
                hover_list: tok.hover,
                row_sel: accent,
                row_sel_text: accent_ink,
                folder: (0xe8, 0xb8, 0x4a),
                folder_dark: (0xb8, 0x8a, 0x22),
                folder_back: (0xc9, 0x9a, 0x2e),
                person: (0x9f, 0xc8, 0xff),
                person_dark: (0x4a, 0x7f, 0xb8),
                shield_blue: (0x3a, 0x7b, 0xd5),
                cp_page: tok.canvas,
                cp_head: tok.text,
                cp_text: tok.text,
                cp_dim: tok.muted,
                cp_addr_line: tok.border,
                cp_strip: tok.sidebar,
                scrollbar_track: tok.sidebar,
                scrollbar_thumb: tok.border,
                scrollbar_thumb_hover: tok.border_strong,
                indicator_bg: tok.sidebar,
                indicator_border: tok.border_strong,
                indicator_disabled_bg: tok.card,
                indicator_disabled_border: tok.border,
            }
        }
    }

    pub fn resolve(snap: &ThemeSnapshot, theme_setting: &str, cli_override: Option<ThemeMode>) -> Self {
        let mode = cli_override.unwrap_or_else(|| match theme_setting {
            "light" => ThemeMode::Light,
            "dark" => ThemeMode::Dark,
            _ => snap.mode(ThemeTarget::Apps),
        });
        let corners = CornerStyle::from_ui_style(theme::effective_ui_style(crate::shares::APP));
        let tok = ModernTokens::from_mode_accent(mode == ThemeMode::Light, &snap.accent);
        Self::from_tokens(tok, corners)
    }

    #[inline]
    pub fn radius(&self, logical_r: f32, scale: f32) -> f32 {
        if self.corner_style.is_rounded() {
            (logical_r * scale).max(2.0)
        } else {
            0.0
        }
    }

    #[inline]
    pub fn pill_radius(&self, h: i32) -> f32 {
        if self.corner_style.is_rounded() {
            h as f32 * 0.5
        } else {
            0.0
        }
    }

    #[inline]
    pub fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
        mix_rgb(a, b, t)
    }
}

/// Convert a 100% logical pixel measurement to device pixels at `scale`.
#[inline]
pub fn px(v: i32, scale: f32) -> i32 {
    ((v as f32) * scale).round() as i32
}

#[cfg(test)]
mod contrast_tests {
    use super::*;

    /// Pitch-black, pure-white and mid-tone accents must never blend into the window.
    #[test]
    fn accent_stays_visible_and_readable() {
        for light in [false, true] {
            for acc in ["#000000", "#ffffff", "#202020", "#f0f0f0", "#ffff00", "#0078d7"] {
                let p = Palette::for_mode(light, acc);
                let r = nfua_common_rs::theme::contrast_ratio_rgb(p.accent, p.card_bg);
                assert!(r >= 3.5, "{acc} light={light}: {r:.2}");
                assert_eq!(p.accent_ink, nfua_common_rs::theme::contrast_ink(p.accent), "{acc} light={light}");
            }
        }
    }
}
