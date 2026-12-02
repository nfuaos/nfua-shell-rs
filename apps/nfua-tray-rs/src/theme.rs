//! Exact 1:1 Dark & Light colour table mirroring `nfua-tray/app.py` (`LOOKS`).
//!
//! Follows the shell-wide dark/light mode (`~/.config/nfua/shell/theme.json`,
//! key `"shell"`). Missing or corrupt theme file defaults to Dark.

use nfua_common_rs::theme::{ThemeMode, ThemeTarget};

/// All 20 colour roles of the "Notification Area Icons" window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrayPalette {
    pub bg: (u8, u8, u8),
    pub card: (u8, u8, u8),
    pub text: (u8, u8, u8),
    pub dim: (u8, u8, u8),
    pub dim2: (u8, u8, u8),
    pub line: (u8, u8, u8),
    pub hover: (u8, u8, u8),
    pub accent: (u8, u8, u8),
    pub accent_hover: (u8, u8, u8),
    pub on_accent: (u8, u8, u8),
    pub knob: (u8, u8, u8),
    pub drop: (u8, u8, u8),
    pub popup_edge: (u8, u8, u8),
    pub popup_hover: (u8, u8, u8),
    pub field_hover: (u8, u8, u8),
    pub field_edge: (u8, u8, u8),
    pub field_edge_hover: (u8, u8, u8),
    pub scroll_bg: (u8, u8, u8),
    pub scroll_handle: (u8, u8, u8),
    pub scroll_hover: (u8, u8, u8),
}

/// Shell theme target used by `nfua-tray` (matches `WHICH = "shell"` in `app.py`).
pub const THEME_TARGET: ThemeTarget = ThemeTarget::Shell;

pub const DARK_PALETTE: TrayPalette = TrayPalette {
    bg: (0x20, 0x20, 0x20),               // #202020
    card: (0x2b, 0x2b, 0x2b),             // #2b2b2b
    text: (0xff, 0xff, 0xff),             // #ffffff
    dim: (0xa6, 0xa6, 0xa6),              // #a6a6a6
    dim2: (0x6e, 0x6e, 0x6e),             // #6e6e6e
    line: (0x3a, 0x3a, 0x3a),             // #3a3a3a
    hover: (0x33, 0x33, 0x33),            // #333333
    accent: (0x00, 0x78, 0xd7),           // #0078d7
    accent_hover: (0x1a, 0x8a, 0xe6),     // #1a8ae6
    on_accent: (0xff, 0xff, 0xff),        // #ffffff
    knob: (0xcc, 0xcc, 0xcc),             // #cccccc
    drop: (0x1a, 0x3d, 0x5c),             // #1a3d5c
    popup_edge: (0x76, 0x76, 0x76),       // #767676
    popup_hover: (0x41, 0x41, 0x41),      // #414141
    field_hover: (0x3a, 0x3a, 0x3a),      // #3a3a3a
    field_edge: (0x55, 0x55, 0x55),       // #555555
    field_edge_hover: (0x9a, 0x9a, 0x9a), // #9a9a9a
    scroll_bg: (0x17, 0x17, 0x17),        // #171717
    scroll_handle: (0x4d, 0x4d, 0x4d),    // #4d4d4d
    scroll_hover: (0x7a, 0x7a, 0x7a),     // #7a7a7a
};

pub const LIGHT_PALETTE: TrayPalette = TrayPalette {
    bg: (0xff, 0xff, 0xff),               // #ffffff
    card: (0xf2, 0xf2, 0xf2),             // #f2f2f2
    text: (0x00, 0x00, 0x00),             // #000000
    dim: (0x5f, 0x5f, 0x5f),              // #5f5f5f
    dim2: (0x6b, 0x6b, 0x6b),             // #6b6b6b
    line: (0xd0, 0xd0, 0xd0),             // #d0d0d0
    hover: (0xe0, 0xe0, 0xe0),            // #e0e0e0
    accent: (0x00, 0x67, 0xc0),           // #0067c0
    accent_hover: (0x00, 0x5a, 0x9e),     // #005a9e
    on_accent: (0xff, 0xff, 0xff),        // #ffffff
    knob: (0x33, 0x33, 0x33),             // #333333
    drop: (0xcc, 0xe4, 0xf7),             // #cce4f7
    popup_edge: (0x99, 0x99, 0x99),       // #999999
    popup_hover: (0xda, 0xda, 0xda),      // #dadada
    field_hover: (0xe6, 0xe6, 0xe6),      // #e6e6e6
    field_edge: (0x99, 0x99, 0x99),       // #999999
    field_edge_hover: (0x66, 0x66, 0x66), // #666666
    scroll_bg: (0xf0, 0xf0, 0xf0),        // #f0f0f0
    scroll_handle: (0xc1, 0xc1, 0xc1),    // #c1c1c1
    scroll_hover: (0xa6, 0xa6, 0xa6),     // #a6a6a6
};

impl TrayPalette {
    pub fn for_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Dark => DARK_PALETTE,
            ThemeMode::Light => LIGHT_PALETTE,
        }
    }
}

#[cfg(test)]
pub fn rgb_to_hex(rgb: (u8, u8, u8)) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb.0, rgb.1, rgb.2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::theme::wcag_contrast;

    #[test]
    fn test_dark_palette_exact_hex() {
        assert_eq!(rgb_to_hex(DARK_PALETTE.bg), "#202020");
        assert_eq!(rgb_to_hex(DARK_PALETTE.card), "#2b2b2b");
        assert_eq!(rgb_to_hex(DARK_PALETTE.text), "#ffffff");
        assert_eq!(rgb_to_hex(DARK_PALETTE.dim), "#a6a6a6");
        assert_eq!(rgb_to_hex(DARK_PALETTE.dim2), "#6e6e6e");
        assert_eq!(rgb_to_hex(DARK_PALETTE.line), "#3a3a3a");
        assert_eq!(rgb_to_hex(DARK_PALETTE.hover), "#333333");
        assert_eq!(rgb_to_hex(DARK_PALETTE.accent), "#0078d7");
        assert_eq!(rgb_to_hex(DARK_PALETTE.drop), "#1a3d5c");
    }

    #[test]
    fn test_light_palette_wcag_contrast_pairs() {
        let l = LIGHT_PALETTE;
        let pairs = [
            (l.text, l.bg),
            (l.text, l.card),
            (l.text, l.hover),
            (l.text, l.field_hover),
            (l.text, l.popup_hover),
            (l.text, l.drop),
            (l.dim, l.bg),
            (l.dim, l.card),
            (l.dim, l.hover),
            (l.dim, l.field_hover),
            (l.dim, l.popup_hover),
            (l.dim, l.drop),
            (l.dim2, l.card),
            (l.dim2, l.bg),
            (l.on_accent, l.accent),
            (l.knob, l.bg),
            (l.field_edge_hover, l.card),
        ];
        for (fg, bg) in pairs {
            let fg_h = rgb_to_hex(fg);
            let bg_h = rgb_to_hex(bg);
            let cr = wcag_contrast(&fg_h, &bg_h);
            assert!(
                cr >= 4.5,
                "light contrast {fg_h} on {bg_h} = {cr:.2} < 4.5"
            );
        }
    }
}
