//! Exact 1:1 NFUA Explorer color palette mirroring `look.py` PAIRS (Dark + Light + live accent).

use std::env;
use std::fs;
use std::path::PathBuf;

use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::theme::{self, ThemeMode};

pub type Rgb = (u8, u8, u8);
#[allow(dead_code)]
pub type Rgba = (u8, u8, u8, u8);

pub fn hex_rgb(s: &str) -> Rgb {
    let h = s.trim().trim_start_matches('#');
    if h.len() >= 6 {
        let r = u8::from_str_radix(&h[0..2], 16).unwrap_or(0);
        let g = u8::from_str_radix(&h[2..4], 16).unwrap_or(0);
        let b = u8::from_str_radix(&h[4..6], 16).unwrap_or(0);
        return (r, g, b);
    }
    (0, 120, 215)
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub struct ExplorerPalette {
    pub light: bool,
    pub accent: Rgb,
    // Window / Title bar / Menubar
    pub title: Rgb,
    pub title_inactive: Rgb,
    pub window_frame: Rgb,
    pub tabrow: Rgb,
    pub tabrow_line: Rgb,
    pub tab_hover: Rgb,
    pub file: Rgb,
    pub file_hover: Rgb,
    pub qat_line: Rgb,
    pub qat_hover: Rgba,
    pub qat_sheet: Rgb,
    pub qat_tick: Rgb,
    pub close_hover: Rgb,
    pub close_down: Rgb,
    pub caption_hover: Rgba,
    pub caption_down: Rgba,
    pub help_hover: Rgb,
    // Shared surfaces
    pub bg: Rgb,
    pub pc_bg: Rgb,
    pub nav: Rgb,
    pub chrome: Rgb,
    pub chrome_line: Rgb,
    pub text: Rgb,
    pub dim: Rgb,
    pub disabled: Rgb,
    pub border: Rgb,
    pub hover: Rgb,
    pub selfocus: Rgb,
    pub sel: Rgb,
    pub on_accent: Rgb,
    pub link: Rgb,
    pub bar: Rgb,
    pub bar_full: Rgb,
    pub splitter: Rgb,
    // Address row
    pub arrow_hover: Rgb,
    pub crumb_hover: Rgb,
    pub crumb_near: Rgb,
    pub field: Rgb,
    pub field_focus: Rgb,
    pub search_glyph: Rgb,
    // Navigation pane
    pub nav_hover: Rgb,
    pub nav_current: Rgb,
    pub nav_current_hover: Rgb,
    pub nav_sep: Rgb,
    pub chevron_closed: Rgb,
    pub unpin: Rgb,
    // File list
    pub head_text: Rgb,
    pub head_line: Rgb,
    pub head_hover: Rgb,
    pub head_pressed: Rgb,
    pub cell_sel_hover: Rgb,
    pub edit_bg: Rgb,
    pub edit_text: Rgb,
    pub empty_text: Rgb,
    pub group_chevron: Rgb,
    pub group_hover: Rgb,
    pub group_line: Rgb,
    // Folder tabs
    pub ftab: Rgb,
    pub ftab_text: Rgb,
    pub ftab_hover: Rgb,
    pub ftab_plus: Rgb,
    pub ftab_close: Rgb,
    // Status bar
    pub status: Rgb,
    pub status_line: Rgb,
    pub toggle_on: Rgb,
    pub toggle_on_edge: Rgb,
    pub toggle_hover: Rgb,
    pub slider_groove: Rgb,
    pub slider_handle: Rgb,
    pub slider_handle_hover: Rgb,
    // Scrollbars
    pub scroll_track: Rgb,
    pub scroll_handle: Rgb,
    pub scroll_handle_hover: Rgb,
    // Dialogs & Copy Window
    pub dialog: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_pressed: Rgb,
    pub button_border: Rgb,
    pub button_border_hover: Rgb,
    pub progress_track: Rgb,
    pub progress_border: Rgb,
    pub progress_chunk: Rgb,
    pub copy_paused: Rgb,
    pub copy_track: Rgb,
    pub copy_frame: Rgb,
    pub graph_bg: Rgb,
    pub graph_line: Rgb,
    pub rule: Rgb,
    pub sub_text: Rgb,
    pub note: Rgb,
    pub warn: Rgb,
    pub pie_free: Rgb,
    pub pie_edge: Rgb,
}

impl ExplorerPalette {
    pub fn for_mode(light: bool, accent_hex: &str) -> Self {
        // Check boxes, switches, selections and the help glyph are painted in the accent; the dialog
        // surface is the hardest one in both modes (darkest in Light, lightest in Dark).
        let surface = if light { (0xf0, 0xf0, 0xf0) } else { (0x2b, 0x2b, 0x2b) };
        let accent = theme::ensure_visible_on_bg(hex_rgb(accent_hex), surface, 3.5);
        let on_accent = theme::contrast_ink(accent);
        if light {
            Self {
                light: true,
                accent,
                title: (0xff, 0xff, 0xff),
                title_inactive: (0x99, 0x99, 0x99),
                window_frame: (0xad, 0xad, 0xad),
                tabrow: (0xf5, 0xf6, 0xf7),
                tabrow_line: (0xda, 0xdb, 0xdc),
                tab_hover: (0xe3, 0xe4, 0xe6),
                file: (0x19, 0x79, 0xca),
                file_hover: (0x10, 0x6e, 0xbe),
                qat_line: (0xc0, 0xc0, 0xc0),
                qat_hover: (0x00, 0x00, 0x00, 0x1a),
                qat_sheet: (0xf5, 0xf5, 0xf5),
                qat_tick: (0xe8, 0x56, 0x2a),
                close_hover: (0xe8, 0x11, 0x23),
                close_down: (0xf1, 0x70, 0x7a),
                caption_hover: (0x00, 0x00, 0x00, 0x1a),
                caption_down: (0x00, 0x00, 0x00, 0x33),
                help_hover: (0x1e, 0x90, 0xff),
                bg: (0xff, 0xff, 0xff),
                pc_bg: (0xff, 0xff, 0xff),
                nav: (0xff, 0xff, 0xff),
                chrome: (0xf5, 0xf6, 0xf7),
                chrome_line: (0xda, 0xdb, 0xdc),
                text: (0x00, 0x00, 0x00),
                dim: (0x44, 0x44, 0x44),
                disabled: (0x6d, 0x6d, 0x6d),
                border: (0xd9, 0xd9, 0xd9),
                hover: (0xe5, 0xf3, 0xff),
                selfocus: (0xcc, 0xe8, 0xff),
                sel: (0xd9, 0xd9, 0xd9),
                on_accent,
                link: (0x00, 0x66, 0xcc),
                bar: (0x26, 0xa0, 0xda),
                bar_full: (0xda, 0x26, 0x26),
                splitter: (0xff, 0xff, 0xff),
                arrow_hover: (0x00, 0x67, 0xc0),
                crumb_hover: (0xcc, 0xe8, 0xff),
                crumb_near: (0xe5, 0xf3, 0xff),
                field: (0xff, 0xff, 0xff),
                field_focus: accent,
                search_glyph: (0x6d, 0x6d, 0x6d),
                nav_hover: (0xe5, 0xf3, 0xff),
                nav_current: (0xcc, 0xe8, 0xff),
                nav_current_hover: (0xb8, 0xdc, 0xf8),
                nav_sep: (0xd9, 0xd9, 0xd9),
                chevron_closed: (0x6d, 0x6d, 0x6d),
                unpin: (0xc4, 0x2b, 0x1c),
                head_text: (0x4c, 0x60, 0x7a),
                head_line: (0xe5, 0xe5, 0xe5),
                head_hover: (0xd9, 0xeb, 0xf9),
                head_pressed: (0xbc, 0xdc, 0xf4),
                cell_sel_hover: (0xb8, 0xdc, 0xf8),
                edit_bg: (0xff, 0xff, 0xff),
                edit_text: (0x00, 0x00, 0x00),
                empty_text: (0x6d, 0x6d, 0x6d),
                group_chevron: (0x6d, 0x6d, 0x6d),
                group_hover: (0x00, 0x66, 0xcc),
                group_line: (0xe2, 0xe2, 0xe2),
                ftab: (0xf0, 0xf0, 0xf0),
                ftab_text: (0x33, 0x33, 0x33),
                ftab_hover: (0xe5, 0xf3, 0xff),
                ftab_plus: (0x44, 0x44, 0x44),
                ftab_close: (0x5a, 0x5a, 0x5a),
                status: (0xff, 0xff, 0xff),
                status_line: (0xc0, 0xc0, 0xc0),
                toggle_on: (0xcc, 0xe8, 0xff),
                toggle_on_edge: (0x99, 0xd1, 0xff),
                toggle_hover: (0xe5, 0xf3, 0xff),
                slider_groove: (0xa0, 0xa0, 0xa0),
                slider_handle: (0x5a, 0x5a, 0x5a),
                slider_handle_hover: (0x00, 0x00, 0x00),
                scroll_track: (0xf0, 0xf0, 0xf0),
                scroll_handle: (0xcd, 0xcd, 0xcd),
                scroll_handle_hover: (0xa6, 0xa6, 0xa6),
                dialog: (0xf0, 0xf0, 0xf0),
                button: (0xe1, 0xe1, 0xe1),
                button_hover: (0xe5, 0xf1, 0xfb),
                button_pressed: (0xcc, 0xe4, 0xf7),
                button_border: (0xad, 0xad, 0xad),
                button_border_hover: accent,
                progress_track: (0xe6, 0xe6, 0xe6),
                progress_border: (0xbc, 0xbc, 0xbc),
                progress_chunk: (0x06, 0xb0, 0x25),
                copy_paused: (0xda, 0xb5, 0x1d),
                copy_track: (0xe6, 0xe6, 0xe6),
                copy_frame: (0xbc, 0xbc, 0xbc),
                graph_bg: (0xff, 0xff, 0xff),
                graph_line: (0x00, 0x00, 0x00),
                rule: (0xdf, 0xdf, 0xdf),
                sub_text: (0x6d, 0x6d, 0x6d),
                note: (0x5a, 0x5a, 0x5a),
                warn: (0xc4, 0x2b, 0x1c),
                pie_free: (0xc8, 0xc8, 0xc8),
                pie_edge: (0x80, 0x80, 0x80),
            }
        } else {
            Self {
                light: false,
                accent,
                title: (0x2b, 0x2b, 0x2b),
                title_inactive: (0x9d, 0x9d, 0x9d),
                window_frame: (0x4a, 0x4a, 0x4a),
                tabrow: (0x00, 0x00, 0x00),
                tabrow_line: (0x00, 0x00, 0x00),
                tab_hover: (0x2f, 0x2f, 0x2f),
                file: (0x5e, 0x5a, 0x5a),
                file_hover: (0x75, 0x71, 0x71),
                qat_line: (0x6a, 0x6a, 0x6a),
                qat_hover: (0xff, 0xff, 0xff, 0x28),
                qat_sheet: (0xf5, 0xf5, 0xf5),
                qat_tick: (0xe8, 0x56, 0x2a),
                close_hover: (0xe8, 0x11, 0x23),
                close_down: (0xf1, 0x70, 0x7a),
                caption_hover: (0xff, 0xff, 0xff, 0x24),
                caption_down: (0xff, 0xff, 0xff, 0x3c),
                help_hover: (0x1e, 0x90, 0xff),
                bg: (0x20, 0x20, 0x20),
                pc_bg: (0x2b, 0x2b, 0x2b),
                nav: (0x19, 0x19, 0x19),
                chrome: (0x19, 0x19, 0x19),
                chrome_line: (0x19, 0x19, 0x19),
                text: (0xff, 0xff, 0xff),
                dim: (0xde, 0xde, 0xde),
                disabled: (0x6d, 0x6d, 0x6d),
                border: (0x53, 0x53, 0x53),
                hover: (0x4d, 0x4d, 0x4d),
                selfocus: (0x77, 0x77, 0x77),
                sel: (0x33, 0x33, 0x33),
                on_accent,
                link: (0x4c, 0xc2, 0xff),
                bar: (0x26, 0xa0, 0xda),
                bar_full: (0xda, 0x26, 0x26),
                splitter: (0x19, 0x19, 0x19),
                arrow_hover: (0x5f, 0xb7, 0xf5),
                crumb_hover: (0x4d, 0x4d, 0x4d),
                crumb_near: (0x3a, 0x3a, 0x3a),
                field: (0x1f, 0x1f, 0x1f),
                field_focus: (0x7a, 0x7a, 0x7a),
                search_glyph: (0xc8, 0xc8, 0xc8),
                nav_hover: (0x2d, 0x2d, 0x2d),
                nav_current: (0x33, 0x33, 0x33),
                nav_current_hover: (0x4d, 0x4d, 0x4d),
                nav_sep: (0x4a, 0x4a, 0x4a),
                chevron_closed: (0xa0, 0xa0, 0xa0),
                unpin: (0xc4, 0x2b, 0x1c),
                head_text: (0xde, 0xde, 0xde),
                head_line: (0x63, 0x63, 0x63),
                head_hover: (0x43, 0x43, 0x43),
                head_pressed: (0x83, 0x83, 0x83),
                cell_sel_hover: (0x8a, 0x8a, 0x8a),
                edit_bg: (0x20, 0x20, 0x20),
                edit_text: (0xf5, 0xf5, 0xf5),
                empty_text: (0xb0, 0xb0, 0xb0),
                group_chevron: (0xc0, 0xc0, 0xc0),
                group_hover: (0x9a, 0xd1, 0xff),
                group_line: (0x2b, 0x2b, 0x2b),
                ftab: (0x26, 0x26, 0x26),
                ftab_text: (0xd6, 0xd6, 0xd6),
                ftab_hover: (0x33, 0x33, 0x33),
                ftab_plus: (0xe0, 0xe0, 0xe0),
                ftab_close: (0xd0, 0xd0, 0xd0),
                status: (0x33, 0x33, 0x33),
                status_line: (0xf7, 0xf7, 0xf7),
                toggle_on: (0x66, 0x66, 0x66),
                toggle_on_edge: (0xb9, 0xb9, 0xb9),
                toggle_hover: (0x4d, 0x4d, 0x4d),
                slider_groove: (0x6d, 0x6d, 0x6d),
                slider_handle: (0xd0, 0xd0, 0xd0),
                slider_handle_hover: (0xff, 0xff, 0xff),
                scroll_track: (0x17, 0x17, 0x17),
                scroll_handle: (0x4d, 0x4d, 0x4d),
                scroll_handle_hover: (0x7a, 0x7a, 0x7a),
                dialog: (0x2b, 0x2b, 0x2b),
                button: (0x33, 0x33, 0x33),
                button_hover: (0x3d, 0x3d, 0x3d),
                button_pressed: (0x66, 0x66, 0x66),
                button_border: (0x9b, 0x9b, 0x9b),
                button_border_hover: (0xd6, 0xd6, 0xd6),
                progress_track: (0xe6, 0xe6, 0xe6),
                progress_border: (0xbc, 0xbc, 0xbc),
                progress_chunk: (0x06, 0xb0, 0x25),
                copy_paused: (0xda, 0xb5, 0x1d),
                copy_track: (0x3d, 0x3d, 0x3d),
                copy_frame: (0x70, 0x70, 0x70),
                graph_bg: (0x2b, 0x2b, 0x2b),
                graph_line: (0xff, 0xff, 0xff),
                rule: (0x3a, 0x3a, 0x3a),
                sub_text: (0xa0, 0xa0, 0xa0),
                note: (0xb8, 0xb8, 0xb8),
                warn: (0xff, 0x9c, 0x9c),
                pie_free: (0xc8, 0xc8, 0xc8),
                pie_edge: (0x1a, 0x1a, 0x1a),
            }
        }
    }

    pub fn live() -> Self {
        let state = theme::current_theme();
        let light = state.apps_mode == ThemeMode::Light;
        Self::for_mode(light, &state.accent)
    }
}

#[derive(Debug, Clone)]
pub struct FramesSettings {
    pub title_active: Option<Rgb>,
    pub title_follow_accent: bool,
    pub button_side_left: bool,
}

impl Default for FramesSettings {
    fn default() -> Self {
        Self {
            title_active: None,
            title_follow_accent: false,
            button_side_left: false,
        }
    }
}

pub fn read_frames_settings() -> FramesSettings {
    let mut out = FramesSettings::default();
    let path = env::var_os("NFUA_FRAMES_SETTINGS")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let p = paths::xdg_base(XdgKind::Config)
                .join("nfua")
                .join("frames")
                .join("settings.json");
            if p.is_file() {
                p
            } else {
                paths::xdg_base(XdgKind::Config)
                    .join("nfua")
                    .join("frames")
                    .join("config.json")
            }
        });
    let Ok(raw) = fs::read_to_string(&path) else {
        return out;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return out;
    };
    if let Some(s) = val.get("title_active").and_then(|v| v.as_str()) {
        let h = s.trim().trim_start_matches('#');
        if h.len() == 6 && h.chars().all(|c| c.is_ascii_hexdigit()) {
            out.title_active = Some(hex_rgb(h));
        }
    }
    if let Some(b) = val.get("title_follow_accent").and_then(|v| v.as_bool()) {
        out.title_follow_accent = b;
    }
    if let Some(side) = val.get("button_side").and_then(|v| v.as_str()) {
        out.button_side_left = side == "left";
    }
    out
}

pub fn is_light_rgb(c: Rgb) -> bool {
    let lin = |v: u8| {
        let f = v as f64 / 255.0;
        if f <= 0.03928 {
            f / 12.92
        } else {
            ((f + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(c.0) + 0.7152 * lin(c.1) + 0.0722 * lin(c.2) > 0.35
}
