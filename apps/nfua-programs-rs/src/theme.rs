//! Exact 1:1 Dark and Light colour tables matching `nfua-programs/look.py`
//! and `nfua_common.theme`.

use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget};

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub light: bool,
    pub window: Rgb,
    pub pane: Rgb,
    pub list_bg: Rgb,
    pub header: Rgb,
    pub header_line: Rgb,
    pub row_hover: Rgb,
    pub row_selected: Rgb,
    pub row_selected_inactive: Rgb,
    pub row_selected_text: Rgb,
    pub bar: Rgb,
    pub line: Rgb,
    pub border: Rgb,
    pub field_border_hover: Rgb,
    pub cmd_hover: Rgb,
    pub cmd_border: Rgb,
    pub pressed: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub disabled_text: Rgb,
    pub warn: Rgb,
    pub title_text: Rgb,
    pub link: Rgb,
    pub accent: Rgb,
    pub glyph: Rgb,
    pub glyph_dim: Rgb,
    pub glyph_faint: Rgb,
    pub arrow: Rgb,
    pub arrow_dim: Rgb,
    pub scroll_track: Rgb,
    pub scroll_handle: Rgb,
    pub scroll_handle_hover: Rgb,
}

impl Palette {
    pub fn for_mode(mode: ThemeMode, accent_hex: &str) -> Self {
        let raw = theme::hex_to_rgb(accent_hex).unwrap_or((0x00, 0x78, 0xd7));
        let window = match mode {
            ThemeMode::Dark => (0x20, 0x20, 0x20),
            ThemeMode::Light => (0xff, 0xff, 0xff),
        };
        let accent = theme::ensure_visible_on_bg(raw, window, 3.5);
        match mode {
            ThemeMode::Dark => Self {
                light: false,
                window: (0x20, 0x20, 0x20),
                pane: (0x19, 0x19, 0x19),
                list_bg: (0x19, 0x19, 0x19),
                header: (0x20, 0x20, 0x20),
                header_line: (0x63, 0x63, 0x63),
                row_hover: (0x2f, 0x2f, 0x2f),
                row_selected: (0x09, 0x47, 0x71),
                row_selected_inactive: (0x38, 0x38, 0x38),
                row_selected_text: (0xff, 0xff, 0xff),
                bar: (0x2b, 0x2b, 0x2b),
                line: (0x3c, 0x3c, 0x3c),
                border: (0x53, 0x53, 0x53),
                field_border_hover: (0xd6, 0xd6, 0xd6),
                cmd_hover: (0x3a, 0x3a, 0x3a),
                cmd_border: (0x5a, 0x5a, 0x5a),
                pressed: (0x66, 0x66, 0x66),
                text: (0xff, 0xff, 0xff),
                text_dim: (0xa6, 0xa6, 0xa6),
                disabled_text: (0x6d, 0x6d, 0x6d),
                warn: (0xff, 0xd2, 0x4c),
                title_text: (0xff, 0xff, 0xff),
                link: (0x4c, 0xc2, 0xff),
                accent,
                glyph: (0xe6, 0xe6, 0xe6),
                glyph_dim: (0x5a, 0x5a, 0x5a),
                glyph_faint: (0xa6, 0xa6, 0xa6),
                arrow: (0xb8, 0xb8, 0xb8),
                arrow_dim: (0x6d, 0x6d, 0x6d),
                scroll_track: (0x17, 0x17, 0x17),
                scroll_handle: (0x4d, 0x4d, 0x4d),
                scroll_handle_hover: (0x7a, 0x7a, 0x7a),
            },
            ThemeMode::Light => Self {
                light: true,
                window: (0xff, 0xff, 0xff),
                pane: (0xff, 0xff, 0xff),
                list_bg: (0xff, 0xff, 0xff),
                header: (0xff, 0xff, 0xff),
                header_line: (0xe5, 0xe5, 0xe5),
                row_hover: (0xe5, 0xf3, 0xff),
                row_selected: (0xcc, 0xe8, 0xff),
                row_selected_inactive: (0xd9, 0xd9, 0xd9),
                row_selected_text: (0x00, 0x00, 0x00),
                bar: (0xf1, 0xf5, 0xfb),
                line: (0xda, 0xe2, 0xed),
                border: (0xad, 0xad, 0xad),
                field_border_hover: (0x17, 0x17, 0x17),
                cmd_hover: (0xdc, 0xeb, 0xfc),
                cmd_border: (0x7e, 0xb4, 0xea),
                pressed: (0xc4, 0xdd, 0xf8),
                text: (0x00, 0x00, 0x00),
                text_dim: (0x57, 0x57, 0x57),
                disabled_text: (0x6d, 0x6d, 0x6d),
                warn: (0x8a, 0x4b, 0x00),
                title_text: (0x1e, 0x32, 0x87),
                link: (0x00, 0x66, 0xcc),
                accent,
                glyph: (0x3c, 0x3c, 0x3c),
                glyph_dim: (0xb4, 0xb4, 0xb4),
                glyph_faint: (0x6d, 0x6d, 0x6d),
                arrow: (0x60, 0x60, 0x60),
                arrow_dim: (0xb4, 0xb4, 0xb4),
                scroll_track: (0xf0, 0xf0, 0xf0),
                scroll_handle: (0xcd, 0xcd, 0xcd),
                scroll_handle_hover: (0xa6, 0xa6, 0xa6),
            },
        }
    }

    pub fn current() -> Self {
        let snap = theme::current_theme();
        Self::for_mode(snap.mode(ThemeTarget::Apps), &snap.accent)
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
                let p = Palette::for_mode(if light { ThemeMode::Light } else { ThemeMode::Dark }, acc);
                let r = nfua_common_rs::theme::contrast_ratio_rgb(p.accent, p.window);
                assert!(r >= 3.5, "{acc} light={light}: {r:.2}");
            }
        }
    }

    /// Body text, dim text, links and warnings stay readable (WCAG AA 4.5:1) on every surface
    /// they are drawn on, selected rows included; disabled labels keep at least 3:1.
    #[test]
    fn text_roles_are_readable_in_dark_and_light() {
        use nfua_common_rs::theme::contrast_ratio_rgb as cr;
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let p = Palette::for_mode(mode, "#0078d7");
            for (name, fg) in [("text", p.text), ("text_dim", p.text_dim), ("link", p.link), ("warn", p.warn)] {
                for (bg_name, bg) in [("window", p.window), ("pane", p.pane), ("list_bg", p.list_bg), ("bar", p.bar)] {
                    let r = cr(fg, bg);
                    assert!(r >= 4.5, "{mode:?} {name} on {bg_name}: {r:.2}");
                }
            }
            for bg in [p.row_selected, p.row_selected_inactive, p.row_hover] {
                assert!(cr(p.row_selected_text, bg) >= 4.5, "{mode:?} selected row text");
            }
            assert!(cr(p.disabled_text, p.window) >= 3.0, "{mode:?} disabled");
        }
    }
}
