//! Exact Dark & Light color palettes matching Control Panel Power Options (`ui.py` PAIRS).

use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget};

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub light: bool,
    pub cp_bg: Rgb,
    pub cp_bar: Rgb,
    pub cp_bar_text: Rgb,
    pub cp_field: Rgb,
    pub cp_field_border: Rgb,
    pub cp_field_hover: Rgb,
    pub cp_menu: Rgb,
    pub cp_menu_line: Rgb,
    pub cp_menu_hover: Rgb,
    pub cp_heading: Rgb,
    pub cp_link: Rgb,
    pub cp_dim: Rgb,
    pub cp_rule: Rgb,
    pub cp_glyph: Rgb,
    pub cp_glyph_off: Rgb,
    pub cp_side: Rgb,
    pub cp_side_line: Rgb,
    pub cp_group: Rgb,
    pub cp_warn: Rgb,
    pub cp_ok: Rgb,
    pub cp_text: Rgb,
    pub cp_text_disabled: Rgb,
    pub cp_info_bg: Rgb,
    pub cp_info_line: Rgb,
    pub accent: Rgb,
    #[allow(dead_code)]
    pub accent_ink: Rgb,
    pub field_bg: Rgb,
    pub field_text: Rgb,
    pub field_border: Rgb,
    pub field_border_hover: Rgb,
    pub btn_bg: Rgb,
    pub btn_hover: Rgb,
    pub btn_border: Rgb,
    pub btn_text: Rgb,
    pub btn_disabled_text: Rgb,
    pub scroll_track: Rgb,
    pub scroll_handle: Rgb,
    pub scroll_handle_hover: Rgb,
    pub scroll_handle_active: Rgb,
    pub radio_border: Rgb,
    pub radio_disabled_bg: Rgb,
}

impl Palette {
    pub fn for_mode(light: bool, accent_hex: &str) -> Self {
        let bg = if light {
            (0xff, 0xff, 0xff)
        } else {
            (0x20, 0x20, 0x20)
        };
        let raw_accent = theme::hex_to_rgb(accent_hex).unwrap_or((0x00, 0x78, 0xd7));
        let accent = theme::ensure_visible_on_bg(raw_accent, bg, 3.5);
        let accent_ink = theme::contrast_ink(accent);
        if light {
            Self {
                light: true,
                cp_bg: (0xff, 0xff, 0xff),
                cp_bar: (0xff, 0xff, 0xff),
                cp_bar_text: (0x00, 0x00, 0x00),
                cp_field: (0xff, 0xff, 0xff),
                cp_field_border: (0xd9, 0xd9, 0xd9),
                cp_field_hover: (0x7e, 0xb4, 0xea),
                cp_menu: (0xff, 0xff, 0xff),
                cp_menu_line: (0xed, 0xed, 0xed),
                cp_menu_hover: (0xe5, 0xf3, 0xff),
                cp_heading: (0x1e, 0x43, 0xad),
                cp_link: (0x1e, 0x64, 0xc8),
                cp_dim: (0x6d, 0x6d, 0x6d),
                cp_rule: (0xde, 0xec, 0xf9),
                cp_glyph: (0x00, 0x00, 0x00),
                cp_glyph_off: (0xb0, 0xb0, 0xb0),
                cp_side: (0xf0, 0xf6, 0xfd),
                cp_side_line: (0xd5, 0xe3, 0xf2),
                cp_group: (0x1e, 0x32, 0x87),
                cp_warn: (0xc5, 0x0f, 0x1f),
                cp_ok: (0x10, 0x7c, 0x10),
                cp_text: (0x00, 0x00, 0x00),
                cp_text_disabled: (0x83, 0x83, 0x83),
                cp_info_bg: (0xf5, 0xf9, 0xff),
                cp_info_line: (0xc9, 0xdc, 0xf3),
                accent,
                accent_ink,
                field_bg: (0xff, 0xff, 0xff),
                field_text: (0x00, 0x00, 0x00),
                field_border: (0x7a, 0x7a, 0x7a),
                field_border_hover: (0x17, 0x17, 0x17),
                btn_bg: (0xe1, 0xe1, 0xe1),
                btn_hover: (0xe5, 0xf1, 0xfb),
                btn_border: (0xad, 0xad, 0xad),
                btn_text: (0x00, 0x00, 0x00),
                btn_disabled_text: (0x7a, 0x7a, 0x7a), // 3.3:1 on btn_bg (0x83 was 2.9:1)
                scroll_track: (0xf0, 0xf0, 0xf0),
                scroll_handle: (0xcd, 0xcd, 0xcd),
                scroll_handle_hover: (0xa6, 0xa6, 0xa6),
                scroll_handle_active: (0x60, 0x60, 0x60),
                radio_border: (0x33, 0x33, 0x33),
                radio_disabled_bg: (0xe6, 0xe6, 0xe6),
            }
        } else {
            Self {
                light: false,
                cp_bg: (0x20, 0x20, 0x20),
                cp_bar: (0x19, 0x19, 0x19),
                cp_bar_text: (0xff, 0xff, 0xff),
                cp_field: (0x19, 0x19, 0x19),
                cp_field_border: (0x53, 0x53, 0x53),
                cp_field_hover: (0x7a, 0x7a, 0x7a),
                cp_menu: (0x2b, 0x2b, 0x2b),
                cp_menu_line: (0x3c, 0x3c, 0x3c),
                cp_menu_hover: (0x41, 0x41, 0x41),
                cp_heading: (0x8a, 0xb4, 0xff),
                cp_link: (0x4c, 0xc2, 0xff),
                cp_dim: (0xa6, 0xa6, 0xa6),
                cp_rule: (0x3c, 0x3c, 0x3c),
                cp_glyph: (0xff, 0xff, 0xff),
                cp_glyph_off: (0x6d, 0x6d, 0x6d),
                cp_side: (0x1b, 0x1b, 0x1b),
                cp_side_line: (0x2b, 0x2b, 0x2b),
                cp_group: (0xd0, 0xd0, 0xd0),
                cp_warn: (0xff, 0x9c, 0x9c),
                cp_ok: (0x7e, 0xd4, 0x92),
                cp_text: (0xff, 0xff, 0xff),
                cp_text_disabled: (0x78, 0x78, 0x78),
                cp_info_bg: (0x26, 0x2a, 0x30),
                cp_info_line: (0x3a, 0x45, 0x52),
                accent,
                accent_ink,
                field_bg: (0x19, 0x19, 0x19),
                field_text: (0xff, 0xff, 0xff),
                field_border: (0x85, 0x85, 0x85),
                field_border_hover: (0xb8, 0xb8, 0xb8),
                btn_bg: (0x33, 0x33, 0x33),
                btn_hover: (0x45, 0x45, 0x45),
                btn_border: (0x66, 0x66, 0x66),
                btn_text: (0xff, 0xff, 0xff),
                btn_disabled_text: (0x80, 0x80, 0x80), // 3.2:1 on btn_bg (0x78 was 2.86:1)
                scroll_track: (0x1f, 0x1f, 0x1f),
                scroll_handle: (0x52, 0x52, 0x52),
                scroll_handle_hover: (0x72, 0x72, 0x72),
                scroll_handle_active: (0x94, 0x94, 0x94),
                radio_border: (0xce, 0xce, 0xce),
                radio_disabled_bg: (0x2b, 0x2b, 0x2b),
            }
        }
    }

    pub fn resolve(pin: &str, cli_override: Option<bool>) -> Self {
        let snap = theme::current_theme();
        let light = if let Some(forced) = cli_override {
            forced
        } else {
            match pin {
                "light" => true,
                "dark" => false,
                _ => snap.mode(ThemeTarget::Apps) == ThemeMode::Light,
            }
        };
        Self::for_mode(light, &snap.accent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::theme::contrast_ratio_rgb;

    #[test]
    fn text_roles_stay_legible_in_dark_and_light() {
        // Body text, links, headings, warnings and menu text: WCAG AA (4.5:1); disabled text
        // must still be readable (3:1) on its own background, in both themes and any accent.
        for light in [false, true] {
            for accent in ["#0078d7", "#ffff00", "#101010", "not-a-colour", ""] {
                let p = Palette::for_mode(light, accent);
                let aa = [
                    ("text", p.cp_text, p.cp_bg),
                    ("bar", p.cp_bar_text, p.cp_bar),
                    ("heading", p.cp_heading, p.cp_bg),
                    ("link", p.cp_link, p.cp_bg),
                    ("dim", p.cp_dim, p.cp_bg),
                    ("group", p.cp_group, p.cp_bg),
                    ("warn", p.cp_warn, p.cp_bg),
                    ("ok", p.cp_ok, p.cp_bg),
                    ("info", p.cp_text, p.cp_info_bg),
                    ("menu", p.cp_text, p.cp_menu),
                    ("menu hover", p.cp_text, p.cp_menu_hover),
                    ("field", p.field_text, p.field_bg),
                    ("button", p.btn_text, p.btn_bg),
                    ("button hover", p.btn_text, p.btn_hover),
                    ("side link", p.cp_link, p.cp_side),
                ];
                for (role, fg, bg) in aa {
                    let r = contrast_ratio_rgb(fg, bg);
                    assert!(r >= 4.5, "light={light} accent={accent:?} {role}: {r:.2}");
                }
                for (role, fg, bg) in [
                    ("disabled", p.cp_text_disabled, p.cp_bg),
                    ("btn disabled", p.btn_disabled_text, p.btn_bg),
                    ("accent", p.accent, p.cp_bg),
                ] {
                    let r = contrast_ratio_rgb(fg, bg);
                    assert!(r >= 3.0, "light={light} accent={accent:?} {role}: {r:.2}");
                }
            }
        }
    }
}
