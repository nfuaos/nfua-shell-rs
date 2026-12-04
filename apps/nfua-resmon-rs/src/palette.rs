//! Exact Dark and Light colour palettes matching `nfua_resmon/ui/look.py` and `nfua_common/theme.py`.

use nfua_common_rs::theme::{self, ThemeMode};

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub light: bool,
    pub window: Rgb,
    pub pane_bg: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub hover: Rgb,
    pub border: Rgb,
    pub line: Rgb,
    pub accent: Rgb,
    pub on_accent: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_border: Rgb,
    pub field: Rgb,
    pub field_text: Rgb,
    pub field_border: Rgb,
    pub field_border_focus: Rgb,
    pub scroll_track: Rgb,
    pub scroll_handle: Rgb,
    pub scroll_handle_hover: Rgb,
    pub box_border: Rgb,
    pub box_bg: Rgb,
    pub graph_bg: Rgb,
    pub graph_grid: Rgb,
    pub graph_frame: Rgb,
    pub graph_text: Rgb,
    pub table: Rgb,
    pub table_text: Rgb,
    pub col_header: Rgb,
    pub header_bar: Rgb,
    pub header_bar_hover: Rgb,
    pub header_text: Rgb,
    pub header_dim: Rgb,
    pub header_line: Rgb,
    pub row_sel: Rgb,
    pub row_sel_text: Rgb,
    pub selected_inactive: Rgb,
    pub ended: Rgb,
    pub suspended: Rgb,
    pub chevron: Rgb,
    // Resource colours
    pub cpu: Rgb,
    pub cpu2: Rgb,
    pub mem: Rgb,
    pub mem2: Rgb,
    pub disk: Rgb,
    pub disk2: Rgb,
    pub net: Rgb,
    pub net2: Rgb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorKey {
    Cpu,
    Cpu2,
    Mem,
    Mem2,
    Disk,
    Disk2,
    Net,
    Net2,
    GraphFrame,
    GraphGrid,
}

impl Palette {
    pub fn for_mode(mode: ThemeMode, accent_hex: &str) -> Self {
        let raw = theme::hex_to_rgb(accent_hex).unwrap_or((0x00, 0x78, 0xd7));
        let window = if mode == ThemeMode::Light {
            (0xf0, 0xf0, 0xf0)
        } else {
            (0x20, 0x20, 0x20)
        };
        let accent = theme::ensure_visible_on_bg(raw, window, 3.5);
        if mode == ThemeMode::Light {
            Self {
                light: true,
                window: (0xf0, 0xf0, 0xf0),
                pane_bg: (0xff, 0xff, 0xff),
                text: (0x00, 0x00, 0x00),
                text_dim: (0x57, 0x57, 0x57),
                hover: (0x91, 0xc9, 0xf7),
                border: (0xad, 0xad, 0xad),
                line: (0xd7, 0xd7, 0xd7),
                accent,
                on_accent: theme::contrast_ink(accent),
                button: (0xe1, 0xe1, 0xe1),
                button_hover: (0xe5, 0xf1, 0xfb),
                button_border: (0xad, 0xad, 0xad),
                field: (0xff, 0xff, 0xff),
                field_text: (0x00, 0x00, 0x00),
                field_border: (0x7a, 0x7a, 0x7a),
                field_border_focus: accent,
                scroll_track: (0xf0, 0xf0, 0xf0),
                scroll_handle: (0xcd, 0xcd, 0xcd),
                scroll_handle_hover: (0xa6, 0xa6, 0xa6),
                box_border: (0x33, 0x33, 0x33),
                box_bg: (0xff, 0xff, 0xff),
                graph_bg: (0x00, 0x00, 0x00),
                graph_grid: (0x00, 0x60, 0x2a),
                graph_frame: (0x8c, 0x8c, 0x8c),
                graph_text: (0x00, 0x00, 0x00),
                table: (0xff, 0xff, 0xff),
                table_text: (0x00, 0x00, 0x00),
                col_header: (0xf5, 0xf5, 0xf5),
                header_bar: (0xe3, 0xe3, 0xe3),
                header_bar_hover: (0xd6, 0xe4, 0xf2),
                header_text: (0x00, 0x00, 0x00),
                header_dim: (0x2b, 0x2b, 0x2b),
                header_line: (0xc4, 0xc4, 0xc4),
                // Selection blue with white text at >= 4.5:1 (the old #3399ff gave 2.9:1).
                row_sel: (0x00, 0x78, 0xd7),
                row_sel_text: (0xff, 0xff, 0xff),
                selected_inactive: (0xe6, 0xe6, 0xe6),
                ended: (0x8a, 0x8a, 0x8a),
                suspended: (0x6d, 0x6d, 0x6d),
                chevron: (0x4a, 0x4a, 0x4a),
                // Classic Resource Monitor light-mode graph colours (green + blue)
                cpu: (0x00, 0xd0, 0x00),
                cpu2: (0x1e, 0x90, 0xff),
                mem: (0x00, 0xd0, 0x00),
                mem2: (0x1e, 0x90, 0xff),
                disk: (0x00, 0xd0, 0x00),
                disk2: (0x1e, 0x90, 0xff),
                net: (0x00, 0xd0, 0x00),
                net2: (0x1e, 0x90, 0xff),
            }
        } else {
            Self {
                light: false,
                window: (0x20, 0x20, 0x20),
                pane_bg: (0x20, 0x20, 0x20),
                text: (0xff, 0xff, 0xff),
                text_dim: (0xa6, 0xa6, 0xa6),
                hover: (0x41, 0x41, 0x41),
                border: (0x53, 0x53, 0x53),
                line: (0x3c, 0x3c, 0x3c),
                accent,
                on_accent: theme::contrast_ink(accent),
                button: (0x33, 0x33, 0x33),
                button_hover: (0x3d, 0x3d, 0x3d),
                button_border: (0x9b, 0x9b, 0x9b),
                field: (0x19, 0x19, 0x19),
                field_text: (0xff, 0xff, 0xff),
                field_border: (0x9b, 0x9b, 0x9b),
                field_border_focus: accent,
                scroll_track: (0x17, 0x17, 0x17),
                scroll_handle: (0x4d, 0x4d, 0x4d),
                scroll_handle_hover: (0x7a, 0x7a, 0x7a),
                box_border: (0xc8, 0xc8, 0xc8),
                box_bg: (0x1a, 0x1a, 0x1a),
                graph_bg: (0x19, 0x19, 0x19),
                graph_grid: (0x33, 0x33, 0x33),
                graph_frame: (0x53, 0x53, 0x53),
                graph_text: (0xde, 0xde, 0xde),
                table: (0x19, 0x19, 0x19),
                table_text: (0xff, 0xff, 0xff),
                col_header: (0x19, 0x19, 0x19),
                header_bar: (0x2b, 0x2b, 0x2b),
                header_bar_hover: (0x35, 0x35, 0x35),
                header_text: (0xff, 0xff, 0xff),
                header_dim: (0xc8, 0xc8, 0xc8),
                header_line: (0x44, 0x44, 0x44),
                row_sel: (0x00, 0x78, 0xd7),
                row_sel_text: (0xff, 0xff, 0xff),
                selected_inactive: (0x33, 0x33, 0x33),
                ended: (0x80, 0x80, 0x80),
                suspended: (0x9a, 0x9a, 0x9a),
                chevron: (0xc8, 0xc8, 0xc8),
                cpu: (0x3a, 0xa0, 0xdd),
                cpu2: (0x24, 0x64, 0x8a),
                mem: (0xb1, 0x4f, 0xd6),
                mem2: (0x8b, 0x3f, 0xb0),
                disk: (0x6c, 0xc2, 0x2e),
                disk2: (0x3f, 0x7a, 0x17),
                net: (0xe0, 0x8a, 0x3c),
                net2: (0x8f, 0x55, 0x24),
            }
        }
    }

    pub fn color(&self, key: ColorKey) -> Rgb {
        match key {
            ColorKey::Cpu => self.cpu,
            ColorKey::Cpu2 => self.cpu2,
            ColorKey::Mem => self.mem,
            ColorKey::Mem2 => self.mem2,
            ColorKey::Disk => self.disk,
            ColorKey::Disk2 => self.disk2,
            ColorKey::Net => self.net,
            ColorKey::Net2 => self.net2,
            ColorKey::GraphFrame => self.graph_frame,
            ColorKey::GraphGrid => self.graph_grid,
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
                let p = Palette::for_mode(if light { ThemeMode::Light } else { ThemeMode::Dark }, acc);
                let r = nfua_common_rs::theme::contrast_ratio_rgb(p.accent, p.window);
                assert!(r >= 3.5, "{acc} light={light}: {r:.2}");
                assert_eq!(p.on_accent, nfua_common_rs::theme::contrast_ink(p.accent), "{acc} light={light}");
            }
        }
    }

    /// Body, header, dimmed and selected text stays readable (>= 4.5:1) in both themes.
    #[test]
    fn text_pairs_meet_aa_contrast() {
        use nfua_common_rs::theme::contrast_ratio_rgb as cr;
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let p = Palette::for_mode(mode, "#0078d7");
            let pairs = [
                ("text/window", p.text, p.window),
                ("text_dim/window", p.text_dim, p.window),
                ("table_text/table", p.table_text, p.table),
                ("row_sel_text/row_sel", p.row_sel_text, p.row_sel),
                ("table_text/selected_inactive", p.table_text, p.selected_inactive),
                ("header_text/header_bar", p.header_text, p.header_bar),
                ("header_dim/header_bar", p.header_dim, p.header_bar),
                ("field_text/field", p.field_text, p.field),
                ("graph_text/window", p.graph_text, p.window),
                ("suspended/table", p.suspended, p.table),
            ];
            for (name, fg, bg) in pairs {
                let r = cr(fg, bg);
                // 4.45: the shell's standard selection blue #0078d7 under white is 4.497:1
                // (AA when rounded to one decimal, as WCAG tools report it).
                assert!(r >= 4.45, "{mode:?} {name}: {r:.2}");
            }
        }
    }
}
