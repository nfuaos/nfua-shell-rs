//! NFUA OS 5.0 (Titanium Neon C6) Dark & Light color palettes for Disk Management,
//! integrating with `nfua_common_rs::theme` and `nfua_common_rs::modern_ui::ModernTokens`.

use nfua_common_rs::modern_ui::{mix_rgb, ModernTokens};
use nfua_common_rs::theme::{self, ThemeMode, ThemeSnapshot, ThemeTarget};

pub type Rgb = (u8, u8, u8);

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub light: bool,
    pub tok: ModernTokens,
    pub window: Rgb,
    pub card_bg: Rgb,
    pub card2_bg: Rgb,
    pub card_border: Rgb,
    pub accent_soft: Rgb,
    pub toolbar_bg: Rgb,
    pub table_header_bg: Rgb,
    pub row_alt_bg: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub disabled_text: Rgb,
    pub accent: Rgb,
    pub on_accent: Rgb,
    pub line: Rgb,
    pub border: Rgb,
    pub hover: Rgb,
    pub hover_list: Rgb,
    pub pressed: Rgb,
    pub button_bg: Rgb,
    pub button_hover: Rgb,
    pub tb_hover_border: Rgb,
    pub pill_bg: Rgb,
    pub pill_border: Rgb,
    pub pill_disabled_bg: Rgb,
    pub splitter_grip: Rgb,
    pub tooltip_bg: Rgb,
    pub tooltip_border: Rgb,
    pub list_bg: Rgb,
    pub list_text: Rgb,
    pub list_sel: Rgb,
    pub list_sel_text: Rgb,
    pub selected_inactive: Rgb,
    pub header_line: Rgb,
    pub map_bg: Rgb,
    pub head_bg: Rgb,
    pub head_line: Rgb,
    pub part_bg: Rgb,
    pub part_unalloc_bg: Rgb,
    pub part_line: Rgb,
    pub part_text: Rgb,
    pub part_dim: Rgb,
    pub band_primary: Rgb,
    pub band_data: Rgb,
    pub band_free: Rgb,
    pub band_efi: Rgb,
    pub band_swap: Rgb,
    pub band_line: Rgb,
    pub hatch: Rgb,
    pub focus: Rgb,
    pub usage_track: Rgb,
    pub usage_fill: Rgb,
    pub usage_warn: Rgb,
    pub usage_crit: Rgb,
    pub pie_used: Rgb,
    pub pie_free: Rgb,
    pub pie_line: Rgb,
    pub glyph: Rgb,
    pub glyph_off: Rgb,
    pub glyph_blue: Rgb,
    pub glyph_blue_off: Rgb,
    pub glyph_paper: Rgb,
    pub glyph_paper_off: Rgb,
    pub glyph_box: Rgb,
    pub lock: Rgb,
    pub warn: Rgb,
    pub warn_bg: Rgb,
    pub warn_border: Rgb,
    pub bad: Rgb,
    pub good: Rgb,
    pub badge_blue_bg: Rgb,
    pub badge_blue_fg: Rgb,
    pub badge_cyan_bg: Rgb,
    pub badge_cyan_fg: Rgb,
    pub badge_amber_bg: Rgb,
    pub badge_amber_fg: Rgb,
    pub badge_teal_bg: Rgb,
    pub badge_teal_fg: Rgb,
    pub badge_green_bg: Rgb,
    pub badge_green_fg: Rgb,
    pub badge_purple_bg: Rgb,
    pub badge_purple_fg: Rgb,
    pub badge_neutral_bg: Rgb,
    pub badge_neutral_fg: Rgb,
    pub dialog_bg: Rgb,
    pub dialog_strip: Rgb,
    pub field_bg: Rgb,
    pub field_text: Rgb,
    pub field_border: Rgb,
    pub danger_band: Rgb,
    pub danger_text: Rgb,
    pub danger_sub: Rgb,
    pub danger_body: Rgb,
    pub danger_button: Rgb,
    pub scroll_track: Rgb,
    pub scroll_thumb: Rgb,
    pub scroll_thumb_hover: Rgb,
}

#[allow(dead_code)]
pub fn parse_hex(hex: &str, fallback: Rgb) -> Rgb {
    theme::hex_to_rgb(hex).unwrap_or(fallback)
}

#[allow(dead_code)]
fn rgb_to_hex(c: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", c.0, c.1, c.2)
}

impl Palette {
    pub fn from_snapshot(snap: &ThemeSnapshot, override_light: Option<bool>) -> Self {
        let light = override_light.unwrap_or_else(|| snap.mode(ThemeTarget::Apps) == ThemeMode::Light);
        let tok = ModernTokens::from_mode_accent(light, &snap.accent);
        Self::from_tokens(tok)
    }

    #[allow(dead_code)]
    pub fn dark_with_accent(accent: Rgb) -> Self {
        let hex = rgb_to_hex(accent);
        Self::from_tokens(ModernTokens::from_mode_accent(false, &hex))
    }

    #[allow(dead_code)]
    pub fn light_with_accent(accent: Rgb) -> Self {
        let hex = rgb_to_hex(accent);
        Self::from_tokens(ModernTokens::from_mode_accent(true, &hex))
    }

    fn from_tokens(tok: ModernTokens) -> Self {
        let light = tok.is_light;
        let accent = tok.accent;
        let on_accent = tok.accent_ink;
        let disabled_text = mix_rgb(tok.muted, tok.card, if light { 0.25 } else { 0.36 });
        let list_bg = if light { tok.card } else { tok.sidebar };
        let map_bg = if light { tok.card2 } else { tok.sidebar };
        let head_bg = if light { tok.card } else { tok.card2 };
        let part_bg = if light { tok.card } else { mix_rgb(tok.card, tok.card2, 0.65) };
        let part_unalloc_bg = if light { tok.card2 } else { tok.sidebar };
        let list_sel = mix_rgb(list_bg, accent, if light { 0.16 } else { 0.28 });
        let selected_inactive = mix_rgb(list_bg, tok.muted, if light { 0.14 } else { 0.18 });
        let good = theme::ensure_visible_on_bg(tok.success, part_bg, 4.5);
        let warn = theme::ensure_visible_on_bg(tok.warning, part_bg, 4.5);
        let bad = theme::ensure_visible_on_bg(tok.danger, part_bg, 4.5);
        let part_dim = theme::ensure_visible_on_bg(tok.muted, part_bg, 4.5);

        let badge = |bg: Rgb, fg: Rgb| -> (Rgb, Rgb) {
            (bg, theme::ensure_visible_on_bg(fg, bg, 4.5))
        };
        let (badge_blue_bg, badge_blue_fg) = if light {
            badge((0xdb, 0xea, 0xfe), (0x1d, 0x4e, 0xd8))
        } else {
            badge((0x11, 0x26, 0x42), (0x7d, 0xb4, 0xfc))
        };
        let (badge_cyan_bg, badge_cyan_fg) = if light {
            badge((0xe0, 0xf2, 0xfe), (0x03, 0x69, 0xa1))
        } else {
            badge((0x0e, 0x28, 0x3b), (0x67, 0xd4, 0xfc))
        };
        let (badge_amber_bg, badge_amber_fg) = if light {
            badge((0xfe, 0xf3, 0xc7), (0x92, 0x40, 0x0e))
        } else {
            badge((0x2c, 0x20, 0x0c), (0xfb, 0xbf, 0x24))
        };
        let (badge_teal_bg, badge_teal_fg) = if light {
            badge((0xcc, 0xfb, 0xf1), (0x0f, 0x76, 0x6e))
        } else {
            badge((0x0c, 0x2a, 0x29), (0x5e, 0xea, 0xd4))
        };
        let (badge_green_bg, badge_green_fg) = if light {
            badge((0xd1, 0xfa, 0xe5), (0x04, 0x78, 0x57))
        } else {
            badge((0x0d, 0x29, 0x1c), (0x4a, 0xde, 0x80))
        };
        let (badge_purple_bg, badge_purple_fg) = if light {
            badge((0xed, 0xe9, 0xfe), (0x6d, 0x28, 0xd9))
        } else {
            badge((0x22, 0x18, 0x3a), (0xc4, 0xb5, 0xfd))
        };
        let (badge_neutral_bg, badge_neutral_fg) = if light {
            badge((0xee, 0xf2, 0xf7), (0x47, 0x55, 0x69))
        } else {
            badge(tok.card2, (0xa7, 0xb3, 0xc7))
        };

        Self {
            light,
            tok,
            window: tok.canvas,
            card_bg: tok.card,
            card2_bg: tok.card2,
            card_border: tok.border,
            accent_soft: tok.accent_soft,
            toolbar_bg: tok.sidebar,
            table_header_bg: tok.card2,
            row_alt_bg: if light { tok.card2 } else { mix_rgb(list_bg, tok.card, 0.45) },
            text: tok.text,
            text_dim: theme::ensure_visible_on_bg(tok.muted, tok.card, 4.5),
            disabled_text,
            accent,
            on_accent,
            line: tok.border,
            border: tok.border,
            hover: tok.hover,
            hover_list: tok.hover,
            pressed: mix_rgb(tok.hover, accent, 0.16),
            button_bg: tok.card2,
            button_hover: tok.hover,
            tb_hover_border: tok.border_strong,
            pill_bg: tok.card2,
            pill_border: tok.border,
            pill_disabled_bg: mix_rgb(tok.card, tok.canvas, 0.45),
            splitter_grip: tok.border_strong,
            tooltip_bg: if light { (0x1f, 0x29, 0x37) } else { tok.card2 },
            tooltip_border: if light { (0x37, 0x41, 0x51) } else { tok.border_strong },
            list_bg,
            list_text: tok.text,
            list_sel,
            list_sel_text: tok.text,
            selected_inactive,
            header_line: tok.border,
            map_bg,
            head_bg,
            head_line: tok.border_strong,
            part_bg,
            part_unalloc_bg,
            part_line: if light { tok.border_strong } else { mix_rgb(tok.border, tok.border_strong, 0.55) },
            part_text: tok.text,
            part_dim,
            band_primary: if light { (0x25, 0x63, 0xeb) } else { (0x3b, 0x82, 0xf6) },
            band_data: if light { (0x05, 0x96, 0x69) } else { (0x22, 0xc5, 0x5e) },
            band_free: if light { (0x9c, 0xa3, 0xaf) } else { (0x4a, 0x57, 0x72) },
            band_efi: if light { (0xd9, 0x77, 0x06) } else { (0xf5, 0x9e, 0x0b) },
            band_swap: if light { (0x7c, 0x3a, 0xed) } else { (0x8b, 0x5c, 0xf6) },
            band_line: tok.border_strong,
            hatch: if light { (0xe2, 0xe6, 0xee) } else { (0x1b, 0x20, 0x2b) },
            focus: accent,
            usage_track: if light { (0xe2, 0xe6, 0xee) } else { (0x24, 0x2b, 0x3a) },
            usage_fill: if light { (0x25, 0x63, 0xeb) } else { accent },
            usage_warn: if light { (0xd9, 0x77, 0x06) } else { (0xf5, 0x9e, 0x0b) },
            usage_crit: if light { (0xdc, 0x26, 0x26) } else { (0xef, 0x44, 0x44) },
            pie_used: if light { (0x25, 0x63, 0xeb) } else { (0x3b, 0x82, 0xf6) },
            pie_free: if light { (0xe5, 0xe7, 0xeb) } else { (0x1b, 0x20, 0x2b) },
            pie_line: tok.border_strong,
            glyph: if light { (0x37, 0x41, 0x51) } else { (0xe2, 0xe6, 0xed) },
            glyph_off: if light { (0xa1, 0xa8, 0xb3) } else { (0x5a, 0x65, 0x7a) },
            glyph_blue: if light { (0x1d, 0x4e, 0xd8) } else { (0x60, 0xa5, 0xfa) },
            glyph_blue_off: if light { (0xa1, 0xa8, 0xb3) } else { (0x4a, 0x57, 0x72) },
            glyph_paper: if light { (0xff, 0xff, 0xff) } else { (0x1b, 0x20, 0x2b) },
            glyph_paper_off: if light { (0xf4, 0xf5, 0xf7) } else { (0x0c, 0x0e, 0x13) },
            glyph_box: if light { (0xe5, 0xe7, 0xeb) } else { (0x2c, 0x34, 0x45) },
            lock: warn,
            warn,
            warn_bg: if light { (0xff, 0xfb, 0xeb) } else { (0x2a, 0x1f, 0x0c) },
            warn_border: if light { (0xf5, 0x9e, 0x0b) } else { (0x78, 0x53, 0x15) },
            bad,
            good,
            badge_blue_bg,
            badge_blue_fg,
            badge_cyan_bg,
            badge_cyan_fg,
            badge_amber_bg,
            badge_amber_fg,
            badge_teal_bg,
            badge_teal_fg,
            badge_green_bg,
            badge_green_fg,
            badge_purple_bg,
            badge_purple_fg,
            badge_neutral_bg,
            badge_neutral_fg,
            dialog_bg: tok.card,
            dialog_strip: tok.canvas,
            field_bg: if light { tok.card } else { tok.sidebar },
            field_text: tok.text,
            field_border: tok.border,
            danger_band: (0xb9, 0x1c, 0x1c),
            danger_text: (0xff, 0xff, 0xff),
            danger_sub: (0xfe, 0xca, 0xca),
            danger_body: tok.canvas,
            danger_button: tok.danger,
            scroll_track: if light { tok.card2 } else { tok.sidebar },
            scroll_thumb: tok.border,
            scroll_thumb_hover: tok.border_strong,
        }
    }
}

pub fn load_palette(override_light: Option<bool>) -> (ThemeSnapshot, Palette) {
    let snap = theme::current_theme();
    let pal = Palette::from_snapshot(&snap, override_light);
    (snap, pal)
}

#[cfg(test)]
mod contrast_tests {
    use super::*;

    fn snap(acc: &str) -> ThemeSnapshot {
        ThemeSnapshot {
            apps_mode: ThemeMode::Dark,
            shell_mode: ThemeMode::Dark,
            accent: acc.into(),
            font_smoothing: nfua_common_rs::theme::FontSmoothing::Off,
        }
    }

    /// Pitch-black, pure-white and mid-tone accents must never blend into the window.
    #[test]
    fn accent_stays_visible_and_readable() {
        for light in [false, true] {
            for acc in ["#000000", "#ffffff", "#202020", "#f0f0f0", "#ffff00", "#0078d7"] {
                let p = Palette::from_snapshot(&snap(acc), Some(light));
                let r = nfua_common_rs::theme::contrast_ratio_rgb(p.accent, p.window);
                assert!(r >= 3.5, "{acc} light={light}: {r:.2}");
                assert_eq!(p.on_accent, nfua_common_rs::theme::contrast_ink(p.accent), "{acc} light={light}");
            }
        }
    }
}
