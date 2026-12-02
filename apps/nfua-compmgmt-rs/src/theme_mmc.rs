//! Modern NFUA System Management Hub Dark & Light palettes (preserving all icon & dialog roles).

use nfua_common_rs::theme::{self, ThemeMode};

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy)]
pub struct MmcPalette {
    pub light: bool,
    // Modern 2-pane Hub surfaces
    pub canvas: Rgb,
    pub sidebar: Rgb,
    pub card: Rgb,
    pub card_hover: Rgb,
    pub hairline: Rgb,
    pub divider: Rgb,
    pub text_muted: Rgb,
    pub pill_bg: Rgb,
    pub nav_hover: Rgb,
    pub nav_active: Rgb,
    pub table_head: Rgb,
    pub table_row_hover: Rgb,
    pub track: Rgb,
    pub badge_ok_bg: Rgb,
    pub badge_ok_fg: Rgb,
    pub badge_warn_bg: Rgb,
    pub badge_warn_fg: Rgb,
    pub badge_info_bg: Rgb,
    pub badge_info_fg: Rgb,
    pub badge_muted_bg: Rgb,
    pub badge_muted_fg: Rgb,
    // Core UI & dialog roles (retained for icons.rs & dialogs_local.rs)
    pub tree: Rgb,
    pub tree_text: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub disabled_text: Rgb,
    pub border: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_border: Rgb,
    pub tree_sel: Rgb,
    pub tree_sel_text: Rgb,
    pub accent: Rgb,
    pub scroll_handle: Rgb,
    pub dialog: Rgb,
    pub dialog_strip: Rgb,
    pub dialog_strip_line: Rgb,
    pub field: Rgb,
    pub field_border: Rgb,
    pub field_text: Rgb,
    // Drawn vector icon palette roles
    pub glyph: Rgb,
    pub glyph_dim: Rgb,
    pub paper: Rgb,
    pub paper_line: Rgb,
    pub folder: Rgb,
    pub folder_dark: Rgb,
    pub blue: Rgb,
    pub green: Rgb,
    pub red: Rgb,
    pub gear: Rgb,
    pub gear_dark: Rgb,
    pub screen: Rgb,
    pub screen_glow: Rgb,
    pub case_col: Rgb,
    pub case_dark: Rgb,
    pub disk: Rgb,
    pub disk_dark: Rgb,
    pub person: Rgb,
    pub person_dark: Rgb,
    pub chart: Rgb,
}

impl MmcPalette {
    pub fn for_mode(mode: ThemeMode, accent_hex: &str) -> Self {
        let raw = theme::hex_to_rgb(accent_hex).unwrap_or((0x00, 0x78, 0xd7));
        // Checked against the pill / sidebar surface, the closest one to the accent in each mode
        let bg = match mode {
            ThemeMode::Dark => (0x1b, 0x20, 0x2b),
            ThemeMode::Light => (0xee, 0xf0, 0xf4),
        };
        let accent = theme::ensure_visible_on_bg(raw, bg, 3.5);
        let on_accent = theme::contrast_ink(accent);
        match mode {
            ThemeMode::Dark => Self {
                light: false,
                canvas: (0x06, 0x07, 0x09),
                sidebar: (0x0c, 0x0e, 0x13),
                card: (0x12, 0x15, 0x1c),
                card_hover: (0x24, 0x2b, 0x3a),
                hairline: (0x2c, 0x34, 0x45),
                divider: (0x2c, 0x34, 0x45),
                text_muted: (0x8f, 0x9b, 0xb0),
                pill_bg: (0x1b, 0x20, 0x2b),
                nav_hover: (0x1b, 0x20, 0x2b),
                nav_active: (0x24, 0x2b, 0x3a),
                table_head: (0x0c, 0x0e, 0x13),
                table_row_hover: (0x24, 0x2b, 0x3a),
                track: (0x1b, 0x20, 0x2b),
                badge_ok_bg: (0x0d, 0x26, 0x19),
                badge_ok_fg: (0x22, 0xc5, 0x5e),
                badge_warn_bg: (0x2a, 0x1f, 0x0c),
                badge_warn_fg: (0xf5, 0x9e, 0x0b),
                badge_info_bg: (0x11, 0x23, 0x38),
                badge_info_fg: (0x5c, 0xc4, 0xff),
                badge_muted_bg: (0x1b, 0x20, 0x2b),
                badge_muted_fg: (0x8f, 0x9b, 0xb0),
                tree: (0x0c, 0x0e, 0x13),
                tree_text: (0xff, 0xff, 0xff),
                text: (0xff, 0xff, 0xff),
                text_dim: (0x8f, 0x9b, 0xb0),
                disabled_text: (0x5a, 0x65, 0x7a),
                border: (0x2c, 0x34, 0x45),
                button: (0x1b, 0x20, 0x2b),
                button_hover: (0x24, 0x2b, 0x3a),
                button_border: (0x4a, 0x57, 0x72),
                tree_sel: accent,
                tree_sel_text: on_accent,
                accent,
                scroll_handle: (0x4a, 0x57, 0x72),
                dialog: (0x12, 0x15, 0x1c),
                dialog_strip: (0x0c, 0x0e, 0x13),
                dialog_strip_line: (0x2c, 0x34, 0x45),
                field: (0x0c, 0x0e, 0x13),
                field_border: (0x2c, 0x34, 0x45),
                field_text: (0xff, 0xff, 0xff),
                glyph: (0xe2, 0xe6, 0xee),
                glyph_dim: (0x8f, 0x9b, 0xb0),
                paper: (0x1b, 0x20, 0x2b),
                paper_line: (0x8f, 0x9b, 0xb0),
                folder: (0xeb, 0xbc, 0x4e),
                folder_dark: (0xb8, 0x8a, 0x22),
                blue: (0x4c, 0xc2, 0xff),
                green: (0x22, 0xc5, 0x5e),
                red: (0xef, 0x44, 0x44),
                gear: (0xa8, 0xb4, 0xc4),
                gear_dark: (0x6c, 0x7a, 0x88),
                screen: (0x2b, 0x6c, 0xb0),
                screen_glow: (0x7f, 0xb8, 0xf0),
                case_col: (0x9a, 0xa6, 0xb2),
                case_dark: (0x4b, 0x56, 0x62),
                disk: (0xb8, 0xc0, 0xc8),
                disk_dark: (0x59, 0x63, 0x6d),
                person: (0x4c, 0x8f, 0xd6),
                person_dark: (0x24, 0x58, 0x8f),
                chart: (0x22, 0xc5, 0x5e),
            },
            ThemeMode::Light => Self {
                light: true,
                canvas: (0xf5, 0xf6, 0xf8),
                sidebar: (0xee, 0xf0, 0xf4),
                card: (0xff, 0xff, 0xff),
                card_hover: (0xfa, 0xfb, 0xfd),
                hairline: (0xdd, 0xe1, 0xe7),
                divider: (0xe6, 0xe9, 0xef),
                text_muted: (0x6e, 0x76, 0x85),
                pill_bg: (0xe6, 0xe9, 0xf0),
                nav_hover: (0xe3, 0xe7, 0xef),
                nav_active: (0xff, 0xff, 0xff),
                table_head: (0xf1, 0xf3, 0xf7),
                table_row_hover: (0xf1, 0xf5, 0xfb),
                track: (0xe3, 0xe6, 0xed),
                badge_ok_bg: (0xe4, 0xf6, 0xe9),
                badge_ok_fg: (0x1a, 0x7a, 0x35),
                badge_warn_bg: (0xfe, 0xf3, 0xdc),
                badge_warn_fg: (0x9a, 0x5b, 0x08),
                badge_info_bg: (0xe5, 0xf1, 0xfd),
                badge_info_fg: (0x00, 0x5c, 0xb3),
                badge_muted_bg: (0xeb, 0xee, 0xf3),
                badge_muted_fg: (0x5c, 0x64, 0x72),
                tree: (0xee, 0xf0, 0xf4),
                tree_text: (0x1a, 0x20, 0x2c),
                text: (0x11, 0x18, 0x27),
                text_dim: (0x5a, 0x62, 0x70),
                disabled_text: (0x8c, 0x94, 0xa3),
                border: (0xcf, 0xd5, 0xde),
                button: (0xff, 0xff, 0xff),
                button_hover: (0xf0, 0xf4, 0xfa),
                button_border: (0xc8, 0xcf, 0xda),
                tree_sel: accent,
                tree_sel_text: on_accent,
                accent,
                scroll_handle: (0xc4, 0xca, 0xd5),
                dialog: (0xf8, 0xf9, 0xfb),
                dialog_strip: (0xee, 0xf0, 0xf4),
                dialog_strip_line: (0xdd, 0xe1, 0xe7),
                field: (0xff, 0xff, 0xff),
                field_border: (0xc8, 0xcf, 0xda),
                field_text: (0x11, 0x18, 0x27),
                glyph: (0x38, 0x41, 0x52),
                glyph_dim: (0x9a, 0xa2, 0xb0),
                paper: (0xff, 0xff, 0xff),
                paper_line: (0x7a, 0x82, 0x90),
                folder: (0xf0, 0xc4, 0x46),
                folder_dark: (0xc5, 0x94, 0x1c),
                blue: (0x00, 0x63, 0xb1),
                green: (0x25, 0x96, 0x40),
                red: (0xd7, 0x26, 0x2e),
                gear: (0x85, 0x92, 0xa2),
                gear_dark: (0x4d, 0x59, 0x66),
                screen: (0x1f, 0x6f, 0xc5),
                screen_glow: (0x9f, 0xd0, 0xff),
                case_col: (0x8f, 0x9a, 0xa6),
                case_dark: (0x4d, 0x59, 0x66),
                disk: (0xc9, 0xd0, 0xd7),
                disk_dark: (0x5f, 0x6a, 0x75),
                person: (0x2f, 0x7e, 0xd8),
                person_dark: (0x1b, 0x4f, 0x8a),
                chart: (0x25, 0x96, 0x40),
            },
        }
    }

    /// Readable text / glyph colour on `fill` (accent, or its hover shade).
    pub fn ink_on(&self, fill: Rgb) -> Rgb {
        theme::contrast_ink(fill)
    }

    pub fn accent_hover(&self) -> Rgb {
        let (r, g, b) = self.accent;
        if self.light {
            (
                (r as f32 * 0.88) as u8,
                (g as f32 * 0.88) as u8,
                (b as f32 * 0.88) as u8,
            )
        } else {
            (
                (r as i32 + ((255 - r as i32) * 18) / 100).min(255) as u8,
                (g as i32 + ((255 - g as i32) * 18) / 100).min(255) as u8,
                (b as i32 + ((255 - b as i32) * 18) / 100).min(255) as u8,
            )
        }
    }

    pub fn accent_tint(&self, bg: Rgb, alpha: f32) -> Rgb {
        let a = alpha.clamp(0.0, 1.0);
        let inv = 1.0 - a;
        (
            (self.accent.0 as f32 * a + bg.0 as f32 * inv).round() as u8,
            (self.accent.1 as f32 * a + bg.1 as f32 * inv).round() as u8,
            (self.accent.2 as f32 * a + bg.2 as f32 * inv).round() as u8,
        )
    }
}

#[cfg(test)]
mod contrast_tests {
    use super::*;

    /// Pitch-black, pure-white and mid-tone accents must never blend into the window.
    #[test]
    fn accent_stays_visible_and_readable() {
        for light in [false, true] {
            for acc in ["#000000", "#ffffff", "#202020", "#f0f0f0", "#ffff00", "#0078d7"] {
                let p = MmcPalette::for_mode(if light { ThemeMode::Light } else { ThemeMode::Dark }, acc);
                let r = nfua_common_rs::theme::contrast_ratio_rgb(p.accent, p.sidebar);
                assert!(r >= 3.5, "{acc} light={light}: {r:.2}");
                assert_eq!(p.tree_sel_text, nfua_common_rs::theme::contrast_ink(p.accent), "{acc} light={light}");
            }
        }
    }
}
