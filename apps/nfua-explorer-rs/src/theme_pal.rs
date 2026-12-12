//! Exact 1:1 NFUA Explorer color palette mirroring `look.py` PAIRS (Dark + Light + live accent).

use std::env;
use std::fs;
use std::path::PathBuf;
#[cfg(test)]
use std::path::Path;

#[cfg(test)]
use nfua_common_rs::config;
use nfua_common_rs::modern_ui::{self, mix_rgb, ModernPaletteId, ModernTokens};
use nfua_common_rs::paths::{self, XdgKind};
#[cfg(test)]
use nfua_common_rs::theme::UiStyle;
use nfua_common_rs::theme::{self, ThemeMode};
use nfua_ui::palette as neon;
use serde_json::{Map, Value};

/// `app_ui_styles` key for File Explorer in `theme.json`.
pub const APP_STYLE_KEY: &str = "explorer";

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
    /// `true` = Modern (Titanium Neon): rounded inputs, hover pills and rounded scroll thumbs.
    pub modern: bool,
    /// Modern design tokens (only read when `modern`).
    pub tok: ModernTokens,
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
                modern: false,
                tok: neon::tokens_for(ModernPaletteId::TitaniumNeon, true, "#0078d7"),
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
                modern: false,
                tok: neon::tokens_for(ModernPaletteId::TitaniumNeon, false, "#0078d7"),
            }
        }
    }

    pub fn live() -> Self {
        let state = theme::current_theme();
        let light = state.apps_mode == ThemeMode::Light;
        if theme::effective_ui_style(APP_STYLE_KEY).is_modern() {
            let palette = modern_ui::current_palette_id();
            let overrides = modern_ui::current_custom_colors();
            Self::modern(resolve_modern_tokens(palette, light, &state.accent, &overrides))
        } else {
            Self::for_mode(light, &state.accent)
        }
    }

    /// Resolve a palette directly from a `shell/theme.json` file path without reading env pins.
    #[cfg(test)]
    pub fn from_theme_file(path: &Path) -> Self {
        let (apps_mode, _, accent) = theme::read_theme_from(path);
        let light = apps_mode == ThemeMode::Light;
        let map = config::read(path);
        let app_style = map
            .get("app_ui_styles")
            .and_then(Value::as_object)
            .and_then(|o| o.get(APP_STYLE_KEY))
            .and_then(Value::as_str)
            .and_then(UiStyle::from_str_opt);
        let style = app_style.unwrap_or_else(|| theme::read_ui_style_from(path));
        if style.is_modern() {
            let palette = map
                .get("modern_palette")
                .and_then(Value::as_str)
                .and_then(ModernPaletteId::from_str_opt)
                .unwrap_or(ModernPaletteId::TitaniumNeon);
            let overrides = map
                .get("modern_colors")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Self::modern(resolve_modern_tokens(palette, light, &accent, &overrides))
        } else {
            Self::for_mode(light, &accent)
        }
    }

    /// Palette for an explicit style (tests, previews).
    #[cfg(test)]
    pub fn for_style(light: bool, accent_hex: &str, style: UiStyle) -> Self {
        if style.is_modern() {
            Self::modern(neon::tokens_for(ModernPaletteId::TitaniumNeon, light, accent_hex))
        } else {
            Self::for_mode(light, accent_hex)
        }
    }

    /// Modern (Titanium Neon) palette from design tokens. Window-caption colours
    /// (close red, caption alpha overlays, QAT sheet) keep their Classic values.
    pub fn modern(tok: ModernTokens) -> Self {
        let light = tok.is_light;
        let n = neon::surfaces_for_tokens(&tok);
        let acc = tok.accent;
        let soft = tok.accent_soft;
        let lift = |c: Rgb, t: f32| if light { mix_rgb(c, (0, 0, 0), t) } else { mix_rgb(c, (255, 255, 255), t) };
        Self {
            light,
            accent: acc,
            title: n.header,
            title_inactive: n.muted,
            window_frame: n.border,
            tabrow: n.header,
            tabrow_line: n.border,
            tab_hover: n.hover,
            file: acc,
            file_hover: lift(acc, 0.12),
            qat_line: n.border,
            help_hover: acc,
            bg: n.surface,
            pc_bg: n.surface,
            nav: n.sidebar,
            chrome: n.header,
            chrome_line: n.border,
            text: n.text,
            dim: n.muted,
            disabled: mix_rgb(n.muted, n.surface, 0.45),
            border: n.border,
            hover: n.row_hover,
            selfocus: soft,
            sel: mix_rgb(n.surface, acc, if light { 0.10 } else { 0.14 }),
            on_accent: tok.accent_ink,
            link: acc,
            bar: acc,
            bar_full: tok.danger,
            splitter: n.border,
            arrow_hover: acc,
            crumb_hover: n.hover,
            crumb_near: n.hover,
            field: n.sidebar,
            field_focus: acc,
            search_glyph: n.muted,
            nav_hover: n.hover,
            nav_current: soft,
            nav_current_hover: mix_rgb(soft, acc, 0.15),
            nav_sep: n.border,
            chevron_closed: n.muted,
            head_text: n.muted,
            head_line: n.border,
            head_hover: n.hover,
            head_pressed: mix_rgb(n.hover, acc, 0.20),
            cell_sel_hover: mix_rgb(soft, acc, 0.15),
            edit_bg: n.surface,
            edit_text: n.text,
            empty_text: n.muted,
            group_chevron: n.muted,
            group_hover: acc,
            group_line: n.border,
            ftab: n.header,
            ftab_text: n.text,
            ftab_hover: n.hover,
            ftab_plus: n.muted,
            ftab_close: n.muted,
            status: n.base,
            status_line: n.border,
            toggle_on: soft,
            toggle_on_edge: acc,
            toggle_hover: n.hover,
            slider_groove: n.border_strong,
            slider_handle: n.muted,
            slider_handle_hover: n.text,
            scroll_track: n.surface,
            scroll_handle: n.border_strong,
            scroll_handle_hover: n.muted,
            dialog: n.surface,
            button: n.header,
            button_hover: n.hover,
            button_pressed: mix_rgb(n.hover, acc, 0.18),
            button_border: n.border,
            button_border_hover: acc,
            progress_track: n.sidebar,
            progress_border: n.border,
            copy_track: n.sidebar,
            copy_frame: n.border,
            graph_bg: n.base,
            graph_line: n.text,
            rule: n.border,
            sub_text: n.muted,
            note: n.muted,
            pie_free: n.border_strong,
            pie_edge: n.border,
            modern: true,
            tok,
            ..Self::for_mode(light, "#0078d7")
        }
    }

    /// Fill a highlight rect: Classic = the exact flat `fill_rect`; Modern = a rounded
    /// hover / selection pill of logical radius `r_lpx`, inset `inset` px horizontally.
    #[allow(clippy::too_many_arguments)]
    pub fn fill_highlight(
        &self,
        surf: &mut nfua_common_rs::shm_surface::ShmSurface,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        col: Rgb,
        r_lpx: i32,
        inset: i32,
        scale: f32,
    ) {
        if self.modern {
            let iw = (w - inset * 2).max(1);
            nfua_ui::widgets::draw_hover_pill(surf, x + inset, y, iw, h, col, r_lpx, scale);
        } else {
            surf.fill_rect(x, y, w, h, col);
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct FramesSettings {
    pub title_active: Option<Rgb>,
    pub title_follow_accent: bool,
    pub button_side_left: bool,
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

fn color_is_light(rgb: Rgb) -> bool {
    (u32::from(rgb.0) * 299 + u32::from(rgb.1) * 587 + u32::from(rgb.2) * 114) >= 128_000
}

/// Resolve Modern Design tokens for `(palette, is_light, accent_hex)`, honouring
/// `modern_colors` surface, card, and ink overrides for both dark themes and cozy warm /
/// soft pastel light themes while keeping WCAG AA contrast intact.
pub fn resolve_modern_tokens(
    palette: ModernPaletteId,
    is_light: bool,
    accent_hex: &str,
    overrides: &Map<String, Value>,
) -> ModernTokens {
    let mut tok = neon::tokens_for(palette, is_light, accent_hex);
    if overrides.is_empty() {
        return tok;
    }
    let get = |k: &str| {
        overrides
            .get(k)
            .and_then(Value::as_str)
            .and_then(theme::hex_to_rgb)
    };
    let override_light = get("canvas")
        .or_else(|| get("card"))
        .or_else(|| get("sidebar"))
        .or_else(|| get("card2"))
        .map(color_is_light);

    if is_light {
        if override_light == Some(true) {
            if let Some(c) = get("canvas") {
                tok.canvas = c;
            }
            if let Some(c) = get("sidebar") {
                tok.sidebar = c;
            }
            if let Some(c) = get("card") {
                tok.card = c;
            }
            if let Some(c) = get("card2") {
                tok.card2 = c;
            }
            if let Some(c) = get("hover") {
                tok.hover = c;
            }
            if let Some(c) = get("border") {
                tok.border = c;
            }
            if let Some(c) = get("border_strong") {
                tok.border_strong = c;
            }
            if let Some(c) = get("text") {
                tok.text = c;
            }
            if let Some(c) = get("muted") {
                tok.muted = c;
            }
            tok.key_num = get("key_num").unwrap_or(tok.card);
            tok.key_op = get("key_op").unwrap_or(tok.sidebar);
            if let Some(c) = get("success") {
                tok.success = c;
            }
            if let Some(c) = get("warning") {
                tok.warning = c;
            }
            if let Some(c) = get("danger") {
                tok.danger = c;
            }
            tok.accent = theme::ensure_visible_on_bg(tok.accent, tok.card, 3.5);
            if theme::contrast_ratio_rgb(tok.accent, tok.canvas) < 3.5 {
                tok.accent = theme::ensure_visible_on_bg(tok.accent, tok.canvas, 3.5);
            }
            if theme::contrast_ratio_rgb(tok.accent, tok.card2) < 3.5 {
                tok.accent = theme::ensure_visible_on_bg(tok.accent, tok.card2, 3.5);
            }
            tok.accent_ink = theme::contrast_ink(tok.accent);
            tok.accent_soft = mix_rgb(tok.card, tok.accent, 0.14);
            tok.text = theme::ensure_visible_on_bg(tok.text, tok.card, 4.5);
            for bg in [tok.sidebar, tok.canvas, tok.card2] {
                if theme::contrast_ratio_rgb(tok.text, bg) < 4.5 {
                    tok.text = theme::ensure_visible_on_bg(tok.text, bg, 4.5);
                }
            }
            tok.muted = theme::ensure_visible_on_bg(tok.muted, tok.card, 4.5);
            for bg in [tok.sidebar, tok.canvas, tok.card2] {
                if theme::contrast_ratio_rgb(tok.muted, bg) < 4.5 {
                    tok.muted = theme::ensure_visible_on_bg(tok.muted, bg, 4.5);
                }
            }
        } else if override_light.is_none() {
            if let Some(c) = get("text").filter(|&c| !color_is_light(c)) {
                tok.text = theme::ensure_visible_on_bg(c, tok.card, 4.5);
            }
            if let Some(c) = get("muted").filter(|&c| !color_is_light(c)) {
                tok.muted = theme::ensure_visible_on_bg(c, tok.card, 4.5);
            }
            if let Some(c) = get("success") {
                tok.success = c;
            }
            if let Some(c) = get("warning") {
                tok.warning = c;
            }
            if let Some(c) = get("danger") {
                tok.danger = c;
            }
        }
    } else if override_light != Some(true) {
        tok.apply_overrides(overrides);
        tok.muted = theme::ensure_visible_on_bg(tok.muted, tok.card, 4.5);
    }
    tok
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::themes_gallery::{apply_theme_to_config_dir, find_theme};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_cfg_dir(label: &str) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "nfua-explorer-theme-pal-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn warm_cream_and_pastel_presets_propagate_with_wcag_aa_contrast() {
        let dir = temp_cfg_dir("warm-pastel");
        let theme_json = dir.join("shell").join("theme.json");

        for id in ["warm-cream", "latte-linen", "sakura-pastel", "sky-pastel"] {
            let preset = find_theme(id).expect("preset exists");
            apply_theme_to_config_dir(preset, &dir).expect("apply preset");
            let pal = ExplorerPalette::from_theme_file(&theme_json);

            assert!(pal.light, "{id} must be light mode");
            assert!(pal.modern, "{id} must be modern style");
            assert_eq!(pal.bg, preset.card_bg, "{id} file pane bg");
            assert_eq!(pal.pc_bg, preset.card_bg, "{id} This PC bg");
            assert_eq!(pal.status, preset.surface_bg, "{id} status bar");
            assert_eq!(pal.text, preset.text_fg, "{id} primary ink");
            assert_eq!(pal.dim, preset.muted_fg, "{id} muted ink");
            assert_ne!(pal.nav, (0xea, 0xf0, 0xf8), "{id} sidebar must not stay cool blue");
            assert_ne!(pal.chrome, (0xf6, 0xf9, 0xfd), "{id} toolbar must not stay cool blue");

            for (slot, surf) in [
                ("bg", pal.bg),
                ("nav", pal.nav),
                ("chrome", pal.chrome),
                ("status", pal.status),
                ("hover", pal.hover),
                ("selfocus", pal.selfocus),
            ] {
                assert!(
                    theme::contrast_ratio_rgb(pal.text, surf) >= 4.5,
                    "{id} text on {slot} failed WCAG AA"
                );
            }
            for (slot, surf) in [("bg", pal.bg), ("nav", pal.nav), ("status", pal.status)] {
                assert!(
                    theme::contrast_ratio_rgb(pal.dim, surf) >= 4.5,
                    "{id} dim on {slot} failed WCAG AA"
                );
            }
            assert!(
                theme::contrast_ratio_rgb(pal.accent, pal.bg) >= 3.5,
                "{id} accent failed WCAG UI contrast on bg"
            );
            assert!(
                theme::contrast_ratio_rgb(pal.accent, pal.status) >= 3.5,
                "{id} accent failed WCAG UI contrast on status"
            );
        }

        // Warm Cream exact warm-paper tokens spot check
        let wc = find_theme("warm-cream").unwrap();
        apply_theme_to_config_dir(wc, &dir).unwrap();
        let wpal = ExplorerPalette::from_theme_file(&theme_json);
        assert_eq!(wpal.status, (0xfa, 0xf5, 0xeb));
        assert_eq!(wpal.bg, (0xff, 0xfd, 0xf8));
        assert_eq!(wpal.text, (0x2c, 0x24, 0x1e));
        assert_eq!(wpal.accent, (0xc8, 0x5a, 0x32));
        // Warm paper surfaces have higher red than blue (never cool Titanium blue)
        assert!(wpal.nav.0 > wpal.nav.2);
        assert!(wpal.chrome.0 > wpal.chrome.2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nfua_obsidian_and_default_modes_stay_faithful_and_ignore_mismatched_overrides() {
        let dir = temp_cfg_dir("obsidian-mismatch");
        let theme_json = dir.join("shell").join("theme.json");

        // 1. NFUA Obsidian keeps canonical deep navy-slate Titanium Neon surfaces
        let obs = find_theme("nfua-obsidian").expect("nfua-obsidian");
        apply_theme_to_config_dir(obs, &dir).unwrap();
        let opal = ExplorerPalette::from_theme_file(&theme_json);
        let default_modern_dark = ExplorerPalette::for_style(false, "#0078d7", UiStyle::Modern);
        assert!(!opal.light);
        assert!(opal.modern);
        assert_eq!(opal.bg, default_modern_dark.bg);
        assert_eq!(opal.nav, default_modern_dark.nav);
        assert_eq!(opal.chrome, default_modern_dark.chrome);
        assert_eq!(opal.status, default_modern_dark.status);
        assert_eq!(opal.text, default_modern_dark.text);

        // 2. Warm Cream modern_colors must NOT bleed if apps is switched to Dark
        let wc = find_theme("warm-cream").unwrap();
        apply_theme_to_config_dir(wc, &dir).unwrap();
        let mut patch = Map::new();
        patch.insert("apps".into(), Value::String("dark".into()));
        config::merge_write(&theme_json, &patch, &[], true).unwrap();
        let dark_after_warm = ExplorerPalette::from_theme_file(&theme_json);
        assert!(!dark_after_warm.light);
        assert_eq!(dark_after_warm.bg, (0x10, 0x18, 0x26));
        assert_eq!(dark_after_warm.text, (0xee, 0xf4, 0xff));

        // 3. Dark modern_colors must NOT bleed if apps is switched to Light
        apply_theme_to_config_dir(obs, &dir).unwrap();
        let mut patch2 = Map::new();
        patch2.insert("apps".into(), Value::String("light".into()));
        config::merge_write(&theme_json, &patch2, &[], true).unwrap();
        let light_after_dark = ExplorerPalette::from_theme_file(&theme_json);
        let default_modern_light = ExplorerPalette::for_style(true, "#0078d7", UiStyle::Modern);
        assert!(light_after_dark.light);
        assert_eq!(light_after_dark.bg, default_modern_light.bg);
        assert_eq!(light_after_dark.status, default_modern_light.status);
        assert_eq!(light_after_dark.text, default_modern_light.text);

        let _ = fs::remove_dir_all(&dir);
    }
}
