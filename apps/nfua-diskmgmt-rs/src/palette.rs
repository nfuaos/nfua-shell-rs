//! Modern Dark & Light color palettes for Disk Management, integrating with `nfua_common_rs::theme`.

use nfua_common_rs::theme::{self, ThemeMode, ThemeSnapshot, ThemeTarget};

pub type Rgb = (u8, u8, u8);

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub light: bool,
    pub window: Rgb,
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

pub fn parse_hex(hex: &str, fallback: Rgb) -> Rgb {
    let s = hex.trim().trim_start_matches('#');
    if s.len() != 6 {
        return fallback;
    }
    let Ok(r) = u8::from_str_radix(&s[0..2], 16) else {
        return fallback;
    };
    let Ok(g) = u8::from_str_radix(&s[2..4], 16) else {
        return fallback;
    };
    let Ok(b) = u8::from_str_radix(&s[4..6], 16) else {
        return fallback;
    };
    (r, g, b)
}

impl Palette {
    pub fn from_snapshot(snap: &ThemeSnapshot, override_light: Option<bool>) -> Self {
        let light = override_light.unwrap_or_else(|| snap.mode(ThemeTarget::Apps) == ThemeMode::Light);
        let accent = parse_hex(&snap.accent, (0x3b, 0x82, 0xf6));
        if light {
            Self::light_with_accent(accent)
        } else {
            Self::dark_with_accent(accent)
        }
    }

    pub fn dark_with_accent(accent: Rgb) -> Self {
        // Pill / button surface: the closest dark surface to the accent
        let accent = theme::ensure_visible_on_bg(accent, (0x1b, 0x20, 0x2b), 3.5);
        Self {
            light: false,
            window: (0x06, 0x07, 0x09),
            toolbar_bg: (0x0c, 0x0e, 0x13),
            table_header_bg: (0x0c, 0x0e, 0x13),
            row_alt_bg: (0x0c, 0x0e, 0x13),
            text: (0xff, 0xff, 0xff),
            text_dim: (0x8f, 0x9b, 0xb0),
            disabled_text: (0x5a, 0x65, 0x7a),
            accent,
            on_accent: theme::contrast_ink(accent),
            line: (0x2c, 0x34, 0x45),
            border: (0x2c, 0x34, 0x45),
            hover: (0x24, 0x2b, 0x3a),
            hover_list: (0x24, 0x2b, 0x3a),
            pressed: (0x1b, 0x20, 0x2b),
            button_bg: (0x1b, 0x20, 0x2b),
            button_hover: (0x24, 0x2b, 0x3a),
            tb_hover_border: (0x4a, 0x57, 0x72),
            pill_bg: (0x1b, 0x20, 0x2b),
            pill_border: (0x2c, 0x34, 0x45),
            pill_disabled_bg: (0x0c, 0x0e, 0x13),
            splitter_grip: (0x4a, 0x57, 0x72),
            tooltip_bg: (0x1b, 0x20, 0x2b),
            tooltip_border: (0x4a, 0x57, 0x72),
            list_bg: (0x06, 0x07, 0x09),
            list_text: (0xff, 0xff, 0xff),
            list_sel: (0x1e, 0x3a, 0x5f),
            list_sel_text: (0xff, 0xff, 0xff),
            selected_inactive: (0x1b, 0x20, 0x2b),
            header_line: (0x2c, 0x34, 0x45),
            map_bg: (0x06, 0x07, 0x09),
            head_bg: (0x12, 0x15, 0x1c),
            head_line: (0x2c, 0x34, 0x45),
            part_bg: (0x12, 0x15, 0x1c),
            part_unalloc_bg: (0x0c, 0x0e, 0x13),
            part_line: (0x2c, 0x34, 0x45),
            part_text: (0xff, 0xff, 0xff),
            part_dim: (0x8f, 0x9b, 0xb0),
            band_primary: (0x3b, 0x82, 0xf6),
            band_data: (0x22, 0xc5, 0x5e),
            band_free: (0x4a, 0x57, 0x72),
            band_efi: (0xf5, 0x9e, 0x0b),
            band_swap: (0x8b, 0x5c, 0xf6),
            band_line: (0x4a, 0x57, 0x72),
            hatch: (0x1b, 0x20, 0x2b),
            focus: (0x60, 0xa5, 0xfa),
            usage_track: (0x1b, 0x20, 0x2b),
            usage_fill: (0x3b, 0x82, 0xf6),
            usage_warn: (0xf5, 0x9e, 0x0b),
            usage_crit: (0xef, 0x44, 0x44),
            pie_used: (0x3b, 0x82, 0xf6),
            pie_free: (0x1b, 0x20, 0x2b),
            pie_line: (0x4a, 0x57, 0x72),
            glyph: (0xe2, 0xe6, 0xed),
            glyph_off: (0x5a, 0x65, 0x7a),
            glyph_blue: (0x60, 0xa5, 0xfa),
            glyph_blue_off: (0x4a, 0x57, 0x72),
            glyph_paper: (0x1b, 0x20, 0x2b),
            glyph_paper_off: (0x0c, 0x0e, 0x13),
            glyph_box: (0x2c, 0x34, 0x45),
            lock: (0xf5, 0x9e, 0x0b),
            warn: (0xf5, 0x9e, 0x0b),
            warn_bg: (0x2a, 0x1f, 0x0c),
            warn_border: (0x78, 0x53, 0x15),
            bad: (0xef, 0x44, 0x44),
            good: (0x22, 0xc5, 0x5e),
            badge_blue_bg: (0x11, 0x23, 0x3d),
            badge_blue_fg: (0x7d, 0xb4, 0xfc),
            badge_cyan_bg: (0x0e, 0x25, 0x36),
            badge_cyan_fg: (0x67, 0xd4, 0xfc),
            badge_amber_bg: (0x2a, 0x1f, 0x0c),
            badge_amber_fg: (0xf5, 0x9e, 0x0b),
            badge_teal_bg: (0x0c, 0x27, 0x26),
            badge_teal_fg: (0x5e, 0xea, 0xd4),
            badge_green_bg: (0x0d, 0x26, 0x19),
            badge_green_fg: (0x22, 0xc5, 0x5e),
            badge_purple_bg: (0x20, 0x17, 0x36),
            badge_purple_fg: (0xc4, 0xb5, 0xfd),
            badge_neutral_bg: (0x1b, 0x20, 0x2b),
            badge_neutral_fg: (0x8f, 0x9b, 0xb0),
            dialog_bg: (0x12, 0x15, 0x1c),
            dialog_strip: (0x0c, 0x0e, 0x13),
            field_bg: (0x0c, 0x0e, 0x13),
            field_text: (0xff, 0xff, 0xff),
            field_border: (0x2c, 0x34, 0x45),
            danger_band: (0x99, 0x1b, 0x1b),
            danger_text: (0xff, 0xff, 0xff),
            danger_sub: (0xfe, 0xca, 0xca),
            danger_body: (0x12, 0x15, 0x1c),
            danger_button: (0xef, 0x44, 0x44),
            scroll_track: (0x06, 0x07, 0x09),
            scroll_thumb: (0x2c, 0x34, 0x45),
            scroll_thumb_hover: (0x4a, 0x57, 0x72),
        }
    }

    pub fn light_with_accent(accent: Rgb) -> Self {
        let accent = theme::ensure_visible_on_bg(accent, (0xf4, 0xf5, 0xf7), 3.5);
        Self {
            light: true,
            window: (0xf4, 0xf5, 0xf7),
            toolbar_bg: (0xf8, 0xf9, 0xfb),
            table_header_bg: (0xf1, 0xf3, 0xf6),
            row_alt_bg: (0xf9, 0xfa, 0xfc),
            text: (0x11, 0x18, 0x27),
            text_dim: (0x5b, 0x64, 0x72),
            disabled_text: (0x9c, 0xa3, 0xaf),
            accent,
            on_accent: theme::contrast_ink(accent),
            line: (0xe2, 0xe5, 0xea),
            border: (0xd0, 0xd5, 0xdd),
            hover: (0xe8, 0xee, 0xf7),
            hover_list: (0xef, 0xf4, 0xfb),
            pressed: (0xd7, 0xe6, 0xf8),
            button_bg: (0xff, 0xff, 0xff),
            button_hover: (0xef, 0xf4, 0xfb),
            tb_hover_border: (0x93, 0xc5, 0xfd),
            pill_bg: (0xff, 0xff, 0xff),
            pill_border: (0xd4, 0xd9, 0xe2),
            pill_disabled_bg: (0xf3, 0xf4, 0xf6),
            splitter_grip: (0x9c, 0xa3, 0xaf),
            tooltip_bg: (0x1f, 0x29, 0x37),
            tooltip_border: (0x37, 0x41, 0x51),
            list_bg: (0xff, 0xff, 0xff),
            list_text: (0x11, 0x18, 0x27),
            list_sel: (0xdb, 0xea, 0xfe),
            list_sel_text: (0x11, 0x18, 0x27),
            selected_inactive: (0xe5, 0xe7, 0xeb),
            header_line: (0xe2, 0xe5, 0xea),
            map_bg: (0xf4, 0xf5, 0xf7),
            head_bg: (0xff, 0xff, 0xff),
            head_line: (0xd5, 0xda, 0xe2),
            part_bg: (0xff, 0xff, 0xff),
            part_unalloc_bg: (0xf7, 0xf8, 0xfa),
            part_line: (0xd5, 0xda, 0xe2),
            part_text: (0x11, 0x18, 0x27),
            part_dim: (0x4b, 0x55, 0x63),
            band_primary: (0x25, 0x63, 0xeb),
            band_data: (0x05, 0x96, 0x69),
            band_free: (0x9c, 0xa3, 0xaf),
            band_efi: (0xd9, 0x77, 0x06),
            band_swap: (0x7c, 0x3a, 0xed),
            band_line: (0x9c, 0xa3, 0xaf),
            hatch: (0xe5, 0xe7, 0xeb),
            focus: (0x25, 0x63, 0xeb),
            usage_track: (0xe5, 0xe7, 0xeb),
            usage_fill: (0x25, 0x63, 0xeb),
            usage_warn: (0xd9, 0x77, 0x06),
            usage_crit: (0xdc, 0x26, 0x26),
            pie_used: (0x25, 0x63, 0xeb),
            pie_free: (0xe5, 0xe7, 0xeb),
            pie_line: (0x9c, 0xa3, 0xaf),
            glyph: (0x37, 0x41, 0x51),
            glyph_off: (0xa1, 0xa8, 0xb3),
            glyph_blue: (0x1d, 0x4e, 0xd8),
            glyph_blue_off: (0xa1, 0xa8, 0xb3),
            glyph_paper: (0xff, 0xff, 0xff),
            glyph_paper_off: (0xf4, 0xf5, 0xf7),
            glyph_box: (0xe5, 0xe7, 0xeb),
            lock: (0xb4, 0x53, 0x09),
            warn: (0xb4, 0x53, 0x09),
            warn_bg: (0xff, 0xfb, 0xeb),
            warn_border: (0xfc, 0xd3, 0x4d),
            bad: (0xdc, 0x26, 0x26),
            good: (0x16, 0xa3, 0x4a),
            badge_blue_bg: (0xdb, 0xea, 0xfe),
            badge_blue_fg: (0x1d, 0x4e, 0xd8),
            badge_cyan_bg: (0xe0, 0xf2, 0xfe),
            badge_cyan_fg: (0x03, 0x69, 0xa1),
            badge_amber_bg: (0xfe, 0xf3, 0xc7),
            badge_amber_fg: (0xb4, 0x53, 0x09),
            badge_teal_bg: (0xcc, 0xfb, 0xf1),
            badge_teal_fg: (0x0f, 0x76, 0x6e),
            badge_green_bg: (0xd1, 0xfa, 0xe5),
            badge_green_fg: (0x04, 0x78, 0x57),
            badge_purple_bg: (0xed, 0xe9, 0xfe),
            badge_purple_fg: (0x6d, 0x28, 0xd9),
            badge_neutral_bg: (0xf1, 0xf5, 0xf9),
            badge_neutral_fg: (0x47, 0x55, 0x69),
            dialog_bg: (0xff, 0xff, 0xff),
            dialog_strip: (0xf4, 0xf5, 0xf7),
            field_bg: (0xff, 0xff, 0xff),
            field_text: (0x11, 0x18, 0x27),
            field_border: (0xcb, 0xd5, 0xe1),
            danger_band: (0xc4, 0x2b, 0x1c),
            danger_text: (0xff, 0xff, 0xff),
            danger_sub: (0xff, 0xe5, 0xe5),
            danger_body: (0xf4, 0xf5, 0xf7),
            danger_button: (0xdc, 0x26, 0x26),
            scroll_track: (0xf4, 0xf5, 0xf7),
            scroll_thumb: (0xcb, 0xd5, 0xe1),
            scroll_thumb_hover: (0x94, 0xa3, 0xb8),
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
