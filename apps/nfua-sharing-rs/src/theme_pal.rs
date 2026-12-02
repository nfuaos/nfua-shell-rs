//! Modern NFUA Settings dark & light palettes for `nfua-sharing-rs`.

use nfua_common_rs::theme::{self, ThemeMode, ThemeSnapshot, ThemeTarget};

pub type Rgb = (u8, u8, u8);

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
    pub toggle_knob: Rgb,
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
    pub fn for_mode(light: bool, accent_hex: &str) -> Self {
        let raw = theme::hex_to_rgb(accent_hex).unwrap_or((0x00, 0x78, 0xd7));
        // Checked against the nested card surface, the closest one to the accent in each mode
        let bg = if light { (0xf6, 0xf8, 0xfb) } else { (0x1b, 0x20, 0x2b) };
        let accent = theme::ensure_visible_on_bg(raw, bg, 3.5);
        let accent_hover = adjust_rgb(accent, if light { -14 } else { 18 });
        let accent_pressed = adjust_rgb(accent, if light { -28 } else { -16 });
        let accent_ink = theme::contrast_ink(accent);
        if light {
            Self {
                light: true,
                accent,
                accent_hover,
                accent_pressed,
                accent_ink,
                page: (0xf3, 0xf5, 0xf8),
                frame: (0xff, 0xff, 0xff),
                card_bg: (0xff, 0xff, 0xff),
                card_sub: (0xf6, 0xf8, 0xfb),
                card_border: (0xdd, 0xe2, 0xea),
                divider: (0xea, 0xee, 0xf5),
                text: (0x18, 0x1c, 0x24),
                text_dim: (0x5a, 0x63, 0x72),
                disabled_text: (0x8c, 0x94, 0xa3),
                head: (0x14, 0x18, 0x20),
                link: (0x00, 0x64, 0xc8),
                link_hover: (0x00, 0x7a, 0xeb),
                dim: (0x5a, 0x63, 0x72),
                border: (0xd0, 0xd7, 0xe2),
                group_line: (0xe2, 0xe6, 0xee),
                dialog_strip_line: (0xdf, 0xe3, 0xeb),
                field: (0xff, 0xff, 0xff),
                field_text: (0x18, 0x1c, 0x24),
                field_border: (0xc6, 0xce, 0xda),
                field_border_hover: (0x8d, 0x98, 0xa8),
                field_border_focus: accent,
                button: (0xf4, 0xf6, 0xf9),
                button_hover: (0xe9, 0xee, 0xf5),
                button_pressed: (0xdc, 0xe4, 0xef),
                button_border: (0xcf, 0xd6, 0xe0),
                button_disabled: (0xf1, 0xf3, 0xf6),
                button_border_disabled: (0xe2, 0xe6, 0xed),
                warn_bg: (0xfd, 0xef, 0xf0),
                warn_line: (0xdc, 0x26, 0x35),
                warn_text: (0x1e, 0x14, 0x16),
                info_bg: (0xff, 0xf8, 0xe6),
                info_line: (0xd9, 0x9b, 0x16),
                ok_bg: (0xe7, 0xf7, 0xed),
                ok_fg: (0x15, 0x7a, 0x3d),
                ok_border: (0xb8, 0xe5, 0xc8),
                off_bg: (0xee, 0xf1, 0xf6),
                off_fg: (0x5a, 0x63, 0x72),
                off_border: (0xd8, 0xde, 0xe8),
                danger_bg: (0xfd, 0xec, 0xee),
                danger_fg: (0xc4, 0x1e, 0x2b),
                danger_border: (0xf2, 0xbf, 0xc5),
                badge_bg: (0xe8, 0xf2, 0xfe),
                badge_fg: (0x00, 0x5c, 0xb8),
                badge_border: (0xc0, 0xda, 0xf8),
                toggle_off: (0xb8, 0xc0, 0xcc),
                toggle_off_hover: (0x9f, 0xa9, 0xb8),
                toggle_knob: (0xff, 0xff, 0xff),
                table: (0xff, 0xff, 0xff),
                table_head: (0xf7, 0xf9, 0xfc),
                hover_list: (0xee, 0xf5, 0xfd),
                row_sel: (0xd8, 0xeb, 0xff),
                row_sel_text: (0x12, 0x18, 0x24),
                folder: (0xf2, 0xc9, 0x4c),
                folder_dark: (0xc9, 0x9a, 0x1e),
                folder_back: (0xdc, 0xae, 0x32),
                person: (0x5b, 0x8f, 0xd6),
                person_dark: (0x2a, 0x5b, 0xa8),
                shield_blue: (0x2a, 0x62, 0xc9),
                cp_page: (0xf3, 0xf5, 0xf8),
                cp_head: (0x14, 0x18, 0x20),
                cp_text: (0x1c, 0x20, 0x28),
                cp_dim: (0x5a, 0x63, 0x72),
                cp_addr_line: (0xdf, 0xe4, 0xec),
                cp_strip: (0xff, 0xff, 0xff),
                scrollbar_track: (0xf0, 0xf2, 0xf6),
                scrollbar_thumb: (0xc5, 0xcc, 0xd6),
                scrollbar_thumb_hover: (0x9e, 0xa8, 0xb6),
                indicator_bg: (0xff, 0xff, 0xff),
                indicator_border: (0x5a, 0x63, 0x72),
                indicator_disabled_bg: (0xec, 0xef, 0xf4),
                indicator_disabled_border: (0xc4, 0xca, 0xd4),
            }
        } else {
            Self {
                light: false,
                accent,
                accent_hover,
                accent_pressed,
                accent_ink,
                page: (0x06, 0x07, 0x09),
                frame: (0x0c, 0x0e, 0x13),
                card_bg: (0x12, 0x15, 0x1c),
                card_sub: (0x1b, 0x20, 0x2b),
                card_border: (0x2c, 0x34, 0x45),
                divider: (0x2c, 0x34, 0x45),
                text: (0xff, 0xff, 0xff),
                text_dim: (0x8f, 0x9b, 0xb0),
                disabled_text: (0x5a, 0x65, 0x7a),
                head: (0xff, 0xff, 0xff),
                link: (0x5c, 0xb8, 0xff),
                link_hover: (0x94, 0xd4, 0xff),
                dim: (0x8f, 0x9b, 0xb0),
                border: (0x2c, 0x34, 0x45),
                group_line: (0x2c, 0x34, 0x45),
                dialog_strip_line: (0x2c, 0x34, 0x45),
                field: (0x0c, 0x0e, 0x13),
                field_text: (0xff, 0xff, 0xff),
                field_border: (0x2c, 0x34, 0x45),
                field_border_hover: (0x4a, 0x57, 0x72),
                field_border_focus: accent,
                button: (0x1b, 0x20, 0x2b),
                button_hover: (0x24, 0x2b, 0x3a),
                button_pressed: (0x12, 0x15, 0x1c),
                button_border: (0x4a, 0x57, 0x72),
                button_disabled: (0x0c, 0x0e, 0x13),
                button_border_disabled: (0x2c, 0x34, 0x45),
                warn_bg: (0x2b, 0x11, 0x16),
                warn_line: (0xef, 0x44, 0x44),
                warn_text: (0xff, 0xff, 0xff),
                info_bg: (0x2a, 0x1f, 0x0c),
                info_line: (0xf5, 0x9e, 0x0b),
                ok_bg: (0x0d, 0x26, 0x19),
                ok_fg: (0x22, 0xc5, 0x5e),
                ok_border: (0x1b, 0x4d, 0x32),
                off_bg: (0x1b, 0x20, 0x2b),
                off_fg: (0x8f, 0x9b, 0xb0),
                off_border: (0x2c, 0x34, 0x45),
                danger_bg: (0x2b, 0x11, 0x16),
                danger_fg: (0xef, 0x44, 0x44),
                danger_border: (0x64, 0x22, 0x2a),
                badge_bg: (0x13, 0x23, 0x3a),
                badge_fg: (0x72, 0xbd, 0xff),
                badge_border: (0x24, 0x41, 0x69),
                toggle_off: (0x2c, 0x34, 0x45),
                toggle_off_hover: (0x4a, 0x57, 0x72),
                toggle_knob: (0xff, 0xff, 0xff),
                table: (0x12, 0x15, 0x1c),
                table_head: (0x0c, 0x0e, 0x13),
                hover_list: (0x24, 0x2b, 0x3a),
                row_sel: accent,
                row_sel_text: (0xff, 0xff, 0xff),
                folder: (0xe8, 0xb8, 0x4a),
                folder_dark: (0xb8, 0x8a, 0x22),
                folder_back: (0xc9, 0x9a, 0x2e),
                person: (0x9f, 0xc8, 0xff),
                person_dark: (0x4a, 0x7f, 0xb8),
                shield_blue: (0x3a, 0x7b, 0xd5),
                cp_page: (0x06, 0x07, 0x09),
                cp_head: (0xff, 0xff, 0xff),
                cp_text: (0xff, 0xff, 0xff),
                cp_dim: (0x8f, 0x9b, 0xb0),
                cp_addr_line: (0x2c, 0x34, 0x45),
                cp_strip: (0x0c, 0x0e, 0x13),
                scrollbar_track: (0x0c, 0x0e, 0x13),
                scrollbar_thumb: (0x2c, 0x34, 0x45),
                scrollbar_thumb_hover: (0x4a, 0x57, 0x72),
                indicator_bg: (0x0c, 0x0e, 0x13),
                indicator_border: (0x4a, 0x57, 0x72),
                indicator_disabled_bg: (0x12, 0x15, 0x1c),
                indicator_disabled_border: (0x2c, 0x34, 0x45),
            }
        }
    }

    pub fn resolve(snap: &ThemeSnapshot, theme_setting: &str, cli_override: Option<ThemeMode>) -> Self {
        let mode = cli_override.unwrap_or_else(|| match theme_setting {
            "light" => ThemeMode::Light,
            "dark" => ThemeMode::Dark,
            _ => snap.mode(ThemeTarget::Apps),
        });
        Self::for_mode(mode == ThemeMode::Light, &snap.accent)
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
