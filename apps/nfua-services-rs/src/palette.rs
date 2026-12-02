//! Modern Dark and Light color palettes for NFUA Services.
//!
//! Dark mode:  `#060709` canvas, `#12151c` cards, `#0c0e13` chrome, `#2c3445` hairlines (C6 — Titanium Neon).
//! Light mode: `#f5f6f8` canvas, `#ffffff` cards/chrome, `#dfe3e8` hairlines.

use nfua_common_rs::theme;

use crate::draw::mix_rgb;

/// Text and glyphs on the solid green / red status buttons (not accent-coloured).
pub const ON_STATUS: (u8, u8, u8) = (0xff, 0xff, 0xff);

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub light: bool,
    // Surfaces & borders
    pub canvas: (u8, u8, u8),
    pub card: (u8, u8, u8),
    pub card_elevated: (u8, u8, u8),
    pub chrome: (u8, u8, u8),
    pub hairline: (u8, u8, u8),
    pub border_strong: (u8, u8, u8),
    pub input_bg: (u8, u8, u8),
    pub code_bg: (u8, u8, u8),
    pub code_text: (u8, u8, u8),
    pub code_err: (u8, u8, u8),
    pub code_warn: (u8, u8, u8),

    // Text
    pub text: (u8, u8, u8),
    pub text_secondary: (u8, u8, u8),
    pub text_muted: (u8, u8, u8),
    pub on_accent: (u8, u8, u8),

    // Row & control states
    pub row_hover: (u8, u8, u8),
    pub row_selected: (u8, u8, u8),
    pub btn_bg: (u8, u8, u8),
    pub btn_hover: (u8, u8, u8),
    pub scroll_track: (u8, u8, u8),
    pub scroll_thumb: (u8, u8, u8),
    pub scroll_thumb_hover: (u8, u8, u8),

    // Accent
    pub accent: (u8, u8, u8),
    pub accent_soft: (u8, u8, u8),
    pub accent_border: (u8, u8, u8),

    // Status pills (Running / Failed / Paused / Stopped)
    pub emerald: (u8, u8, u8),
    pub emerald_bg: (u8, u8, u8),
    pub emerald_border: (u8, u8, u8),
    pub crimson: (u8, u8, u8),
    pub crimson_bg: (u8, u8, u8),
    pub crimson_border: (u8, u8, u8),
    pub amber: (u8, u8, u8),
    pub amber_bg: (u8, u8, u8),
    pub amber_border: (u8, u8, u8),
    pub muted_pill_bg: (u8, u8, u8),
    pub muted_pill_text: (u8, u8, u8),

    // Scope badges
    pub scope_sys_bg: (u8, u8, u8),
    pub scope_sys_text: (u8, u8, u8),
    pub scope_usr_bg: (u8, u8, u8),
    pub scope_usr_text: (u8, u8, u8),

    // Icon palette
    pub glyph: (u8, u8, u8),
    pub glyph_dim: (u8, u8, u8),
    pub paper: (u8, u8, u8),
    pub paper_line: (u8, u8, u8),
    pub gear: (u8, u8, u8),
    pub gear_dark: (u8, u8, u8),
}

fn hex(s: &str) -> (u8, u8, u8) {
    theme::hex_to_rgb(s).unwrap_or((0x3b, 0x82, 0xf6))
}

impl Palette {
    pub fn for_mode(light: bool, accent_hex: &str) -> Self {
        // Checked against the canvas (light) / elevated card (dark), the closest surface per mode
        let bg = if light { (0xf5, 0xf6, 0xf8) } else { (0x1b, 0x20, 0x2b) };
        let accent = theme::ensure_visible_on_bg(hex(accent_hex), bg, 3.5);
        let on_accent = theme::contrast_ink(accent);
        if light {
            let card = (0xff, 0xff, 0xff);
            Self {
                light: true,
                canvas: (0xf5, 0xf6, 0xf8),
                card,
                card_elevated: (0xf8, 0xf9, 0xfb),
                chrome: (0xff, 0xff, 0xff),
                hairline: (0xdf, 0xe3, 0xe8),
                border_strong: (0xc4, 0xcb, 0xd4),
                input_bg: (0xf3, 0xf5, 0xf8),
                code_bg: (0x18, 0x1a, 0x1f),
                code_text: (0xd5, 0xdc, 0xe6),
                code_err: (0xf8, 0x71, 0x71),
                code_warn: (0xfb, 0xbf, 0x24),
                text: (0x16, 0x19, 0x1f),
                text_secondary: (0x52, 0x5a, 0x66),
                text_muted: (0x7d, 0x86, 0x94),
                on_accent,
                row_hover: (0xf2, 0xf5, 0xf9),
                row_selected: mix_rgb(card, accent, 14, 100),
                btn_bg: (0xf1, 0xf3, 0xf6),
                btn_hover: (0xe6, 0xea, 0xf0),
                scroll_track: (0xf2, 0xf4, 0xf7),
                scroll_thumb: (0xc7, 0xce, 0xd8),
                scroll_thumb_hover: (0xa6, 0xb0, 0xbe),
                accent,
                accent_soft: mix_rgb(card, accent, 14, 100),
                accent_border: mix_rgb(card, accent, 55, 100),
                emerald: (0x15, 0x80, 0x3d),
                emerald_bg: (0xe6, 0xf7, 0xec),
                emerald_border: (0xa7, 0xe3, 0xbc),
                crimson: (0xdc, 0x26, 0x26),
                crimson_bg: (0xfd, 0xea, 0xea),
                crimson_border: (0xf5, 0xbc, 0xbc),
                amber: (0xb4, 0x53, 0x09),
                amber_bg: (0xfe, 0xf5, 0xe4),
                amber_border: (0xf3, 0xd2, 0x93),
                muted_pill_bg: (0xec, 0xef, 0xf3),
                muted_pill_text: (0x5c, 0x64, 0x70),
                scope_sys_bg: (0xe6, 0xf2, 0xfc),
                scope_sys_text: (0x03, 0x69, 0xa1),
                scope_usr_bg: (0xf1, 0xeb, 0xfe),
                scope_usr_text: (0x6d, 0x28, 0xd9),
                glyph: (0x38, 0x40, 0x4c),
                glyph_dim: (0x98, 0xa1, 0xae),
                paper: (0xff, 0xff, 0xff),
                paper_line: (0x6b, 0x73, 0x80),
                gear: (0x76, 0x83, 0x94),
                gear_dark: (0x45, 0x50, 0x5e),
            }
        } else {
            let card = (0x12, 0x15, 0x1c);
            Self {
                light: false,
                canvas: (0x06, 0x07, 0x09),
                card,
                card_elevated: (0x1b, 0x20, 0x2b),
                chrome: (0x0c, 0x0e, 0x13),
                hairline: (0x2c, 0x34, 0x45),
                border_strong: (0x4a, 0x57, 0x72),
                input_bg: (0x0c, 0x0e, 0x13),
                code_bg: (0x06, 0x07, 0x09),
                code_text: (0xd5, 0xdc, 0xe6),
                code_err: (0xef, 0x44, 0x44),
                code_warn: (0xf5, 0x9e, 0x0b),
                text: (0xff, 0xff, 0xff),
                text_secondary: (0x8f, 0x9b, 0xb0),
                text_muted: (0x68, 0x74, 0x8a),
                on_accent,
                row_hover: (0x24, 0x2b, 0x3a),
                row_selected: mix_rgb(card, accent, 18, 100),
                btn_bg: (0x1b, 0x20, 0x2b),
                btn_hover: (0x24, 0x2b, 0x3a),
                scroll_track: (0x0c, 0x0e, 0x13),
                scroll_thumb: (0x2c, 0x34, 0x45),
                scroll_thumb_hover: (0x4a, 0x57, 0x72),
                accent,
                accent_soft: mix_rgb(card, accent, 22, 100),
                accent_border: mix_rgb(card, accent, 68, 100),
                emerald: (0x22, 0xc5, 0x5e),
                emerald_bg: (0x0d, 0x26, 0x19),
                emerald_border: (0x1b, 0x4d, 0x32),
                crimson: (0xef, 0x44, 0x44),
                crimson_bg: (0x2b, 0x11, 0x16),
                crimson_border: (0x64, 0x22, 0x2a),
                amber: (0xf5, 0x9e, 0x0b),
                amber_bg: (0x2a, 0x1f, 0x0c),
                amber_border: (0x66, 0x4c, 0x1e),
                muted_pill_bg: (0x1b, 0x20, 0x2b),
                muted_pill_text: (0x8f, 0x9b, 0xb0),
                scope_sys_bg: (0x11, 0x23, 0x38),
                scope_sys_text: (0x7c, 0xc4, 0xfa),
                scope_usr_bg: (0x21, 0x17, 0x33),
                scope_usr_text: (0xc4, 0xb5, 0xfd),
                glyph: (0xe2, 0xe6, 0xed),
                glyph_dim: (0x8f, 0x9b, 0xb0),
                paper: (0x1b, 0x20, 0x2b),
                paper_line: (0x8f, 0x9b, 0xb0),
                gear: (0xa2, 0xae, 0xbd),
                gear_dark: (0x64, 0x71, 0x82),
            }
        }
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
                let p = Palette::for_mode(light, acc);
                let r = nfua_common_rs::theme::contrast_ratio_rgb(p.accent, p.canvas);
                assert!(r >= 3.5, "{acc} light={light}: {r:.2}");
                assert_eq!(p.on_accent, nfua_common_rs::theme::contrast_ink(p.accent), "{acc} light={light}");
            }
        }
    }
}
