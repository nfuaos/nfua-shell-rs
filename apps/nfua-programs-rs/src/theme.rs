//! Official NFUA OS **C6 — Titanium Neon** Dark & Light palettes + `CornerStyle`
//! for `nfua-programs-rs`, powered by `nfua_common_rs::modern_ui::{ModernTokens, mix_rgb}`.

use nfua_common_rs::config;
use nfua_common_rs::modern_ui::{mix_rgb, ModernTokens};
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget};
use serde_json::Value;
use std::env;
use std::path::Path;

pub type Rgb = (u8, u8, u8);

/// Global corner geometry preference (`Rounded` = Code C squircle/pill, `Sharp` = 90° Classic).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CornerStyle {
    #[default]
    Rounded,
    Sharp,
}

impl CornerStyle {
    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "rounded" | "round" | "modern" | "soft_fluent" | "fluent" => Some(Self::Rounded),
            "sharp" | "square" | "classic" | "legacy" => Some(Self::Sharp),
            _ => None,
        }
    }

    pub fn from_theme_file(path: &Path, app_name: &str) -> Self {
        if let Ok(pin) = env::var("NFUA_SHELL_CORNER_STYLE") {
            if let Some(c) = Self::from_str_opt(&pin) {
                return c;
            }
        }
        if let Ok(pin) = env::var("NFUA_SHELL_UI_STYLE") {
            if let Some(c) = Self::from_str_opt(&pin) {
                return c;
            }
        }
        let map = config::read(path);
        if let Some(c) = map
            .get("corner_style")
            .and_then(Value::as_str)
            .and_then(Self::from_str_opt)
        {
            return c;
        }
        if let Some(c) = map
            .get("app_ui_styles")
            .and_then(Value::as_object)
            .and_then(|o| o.get(app_name))
            .and_then(Value::as_str)
            .and_then(Self::from_str_opt)
        {
            return c;
        }
        if let Some(c) = map
            .get("ui_style")
            .and_then(Value::as_str)
            .and_then(Self::from_str_opt)
        {
            return c;
        }
        Self::Rounded
    }

    pub fn current(app_name: &str) -> Self {
        Self::from_theme_file(&theme::theme_file(), app_name)
    }

    pub fn is_sharp(self) -> bool {
        matches!(self, Self::Sharp)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub light: bool,
    pub corners: CornerStyle,
    pub tok: ModernTokens,
    pub window: Rgb,
    pub pane: Rgb,
    pub list_bg: Rgb,
    pub header: Rgb,
    pub header_line: Rgb,
    pub row_alt: Rgb,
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
    pub accent_ink: Rgb,
    pub accent_hover: Rgb,
    pub accent_soft: Rgb,
    pub danger: Rgb,
    pub danger_hover: Rgb,
    pub danger_bg: Rgb,
    pub danger_fg: Rgb,
    pub warn_bg: Rgb,
    pub warn_fg: Rgb,
    pub info_bg: Rgb,
    pub info_fg: Rgb,
    pub good_bg: Rgb,
    pub good_fg: Rgb,
    pub snap_bg: Rgb,
    pub snap_fg: Rgb,
    pub flatpak_bg: Rgb,
    pub flatpak_fg: Rgb,
    pub steam_bg: Rgb,
    pub steam_fg: Rgb,
    pub muted_bg: Rgb,
    pub muted_fg: Rgb,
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
    #[cfg(test)]
    pub fn for_mode(mode: ThemeMode, accent_hex: &str) -> Self {
        Self::for_mode_corners(mode, accent_hex, CornerStyle::Rounded)
    }

    pub fn for_mode_corners(mode: ThemeMode, accent_hex: &str, corners: CornerStyle) -> Self {
        let light = mode == ThemeMode::Light;
        let mut tok = ModernTokens::from_mode_accent(light, accent_hex);
        if corners.is_sharp() {
            tok.r_window = 0;
            tok.r_card = 0;
            tok.r_input = 0;
            tok.r_tile = 0;
            tok.r_pill = 0;
        }
        let accent = tok.accent;
        let accent_ink = tok.accent_ink;
        let accent_hover = if light {
            mix_rgb(accent, (0, 0, 0), 0.12)
        } else {
            mix_rgb(accent, (255, 255, 255), 0.16)
        };
        let danger_hover = if light {
            mix_rgb(tok.danger, (0, 0, 0), 0.12)
        } else {
            mix_rgb(tok.danger, (255, 255, 255), 0.14)
        };
        let disabled_raw = mix_rgb(tok.muted, tok.card, if light { 0.30 } else { 0.40 });
        let disabled_text = theme::ensure_visible_on_bg(disabled_raw, tok.canvas, 3.0);
        let disabled_text = theme::ensure_visible_on_bg(disabled_text, tok.card, 3.0);
        let link = theme::ensure_visible_on_bg(accent, tok.card, 4.5);
        let link = theme::ensure_visible_on_bg(link, tok.canvas, 4.5);
        let link = theme::ensure_visible_on_bg(link, tok.sidebar, 4.5);
        let warn_base = if light {
            (0x9a, 0x4d, 0x00)
        } else {
            tok.warning
        };
        let warn = theme::ensure_visible_on_bg(warn_base, tok.card, 4.5);
        let warn = theme::ensure_visible_on_bg(warn, tok.canvas, 4.5);
        let warn = theme::ensure_visible_on_bg(warn, tok.sidebar, 4.5);

        let good_base = if light { (15, 118, 54) } else { tok.success };
        let danger_base = if light { (185, 28, 28) } else { mix_rgb(tok.danger, (255, 255, 255), 0.20) };
        let cyan_base = if light { (8, 120, 145) } else { (56, 212, 232) };
        let indigo_base = if light { (67, 56, 202) } else { (146, 158, 255) };
        let amber_base = if light { (146, 64, 14) } else { (251, 191, 36) };

        let pill_mix = |c: Rgb, k_l: f32, k_d: f32| mix_rgb(tok.card, c, if light { k_l } else { k_d });
        let info_bg = pill_mix(accent, 0.13, 0.22);
        let mut info_fg = theme::ensure_visible_on_bg(
            if light {
                mix_rgb(accent, (0, 0, 0), 0.18)
            } else {
                mix_rgb(accent, (255, 255, 255), 0.24)
            },
            info_bg,
            4.5,
        );
        if theme::contrast_ratio_rgb(info_fg, tok.accent_soft) < 4.5 {
            info_fg = theme::ensure_visible_on_bg(info_fg, tok.accent_soft, 4.5);
        }
        let good_bg = pill_mix(tok.success, 0.13, 0.20);
        let good_fg = theme::ensure_visible_on_bg(good_base, good_bg, 4.5);
        let warn_bg = pill_mix(tok.warning, 0.14, 0.20);
        let warn_fg = theme::ensure_visible_on_bg(warn_base, warn_bg, 4.5);
        let danger_bg = pill_mix(tok.danger, 0.11, 0.22);
        let danger_fg = theme::ensure_visible_on_bg(danger_base, danger_bg, 4.5);
        let flatpak_bg = pill_mix(cyan_base, 0.12, 0.19);
        let flatpak_fg = theme::ensure_visible_on_bg(cyan_base, flatpak_bg, 4.5);
        let snap_bg = pill_mix(amber_base, 0.13, 0.19);
        let snap_fg = theme::ensure_visible_on_bg(amber_base, snap_bg, 4.5);
        let steam_bg = pill_mix(indigo_base, 0.13, 0.20);
        let steam_fg = theme::ensure_visible_on_bg(indigo_base, steam_bg, 4.5);
        let muted_bg = tok.card2;
        let muted_fg = theme::ensure_visible_on_bg(tok.muted, muted_bg, 4.5);

        let row_alt = mix_rgb(tok.card, tok.canvas, if light { 0.35 } else { 0.28 });
        let row_selected = tok.accent_soft;
        let row_selected_inactive = tok.card2;
        let row_selected_text = theme::ensure_visible_on_bg(tok.text, row_selected, 4.5);

        Self {
            light,
            corners,
            tok,
            window: tok.canvas,
            pane: tok.sidebar,
            list_bg: tok.card,
            header: tok.card2,
            header_line: tok.border,
            row_alt,
            row_hover: tok.hover,
            row_selected,
            row_selected_inactive,
            row_selected_text,
            bar: tok.card,
            line: tok.border,
            border: tok.border_strong,
            field_border_hover: tok.border_strong,
            cmd_hover: tok.hover,
            cmd_border: tok.border_strong,
            pressed: mix_rgb(tok.hover, tok.accent, 0.22),
            text: tok.text,
            text_dim: tok.muted,
            disabled_text,
            warn,
            title_text: tok.text,
            link,
            accent,
            accent_ink,
            accent_hover,
            accent_soft: tok.accent_soft,
            danger: tok.danger,
            danger_hover,
            danger_bg,
            danger_fg,
            warn_bg,
            warn_fg,
            info_bg,
            info_fg,
            good_bg,
            good_fg,
            snap_bg,
            snap_fg,
            flatpak_bg,
            flatpak_fg,
            steam_bg,
            steam_fg,
            muted_bg,
            muted_fg,
            glyph: tok.text,
            glyph_dim: disabled_text,
            glyph_faint: tok.muted,
            arrow: tok.muted,
            arrow_dim: disabled_text,
            scroll_track: tok.sidebar,
            scroll_handle: tok.border_strong,
            scroll_handle_hover: tok.muted,
        }
    }

    #[allow(dead_code)]
    pub fn current() -> Self {
        Self::current_with_corners(CornerStyle::current("programs"))
    }

    pub fn current_with_corners(corners: CornerStyle) -> Self {
        let snap = theme::current_theme();
        Self::for_mode_corners(snap.mode(ThemeTarget::Apps), &snap.accent, corners)
    }

    /// Physical pixel radius for `r_lpx`, or `0` when `CornerStyle::Sharp` is active.
    pub fn radius(&self, r_lpx: i32, w: i32, h: i32, scale: f32) -> i32 {
        if self.corners.is_sharp() {
            0
        } else {
            ModernTokens::radius_px(r_lpx, w, h, scale)
        }
    }

    /// Semantic `(bg, fg, optional_dot)` pill colours for a program source kind.
    pub fn source_pill_colors(&self, kind: &str) -> (Rgb, Rgb, Option<Rgb>) {
        match kind {
            "deb" => (self.info_bg, self.info_fg, Some(self.accent)),
            "flatpak" => (self.flatpak_bg, self.flatpak_fg, Some(self.flatpak_fg)),
            "snap" => (self.snap_bg, self.snap_fg, Some(self.snap_fg)),
            "appimage" => (self.good_bg, self.good_fg, Some(self.tok.success)),
            "steam" => (self.steam_bg, self.steam_fg, Some(self.steam_fg)),
            "shell" => (self.accent_soft, self.info_fg, Some(self.accent)),
            _ => (self.muted_bg, self.muted_fg, None),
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
            }
        }
    }

    /// Body text, dim text, links, warnings and source pills stay readable (WCAG AA 4.5:1)
    /// on every surface they are drawn on, selected rows included; disabled labels keep at least 3:1.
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
            for kind in ["deb", "flatpak", "snap", "appimage", "steam", "shell", "folder"] {
                let (bg, fg, _) = p.source_pill_colors(kind);
                assert!(cr(fg, bg) >= 4.5, "{mode:?} source pill {kind}");
            }
            assert!(cr(p.disabled_text, p.window) >= 3.0, "{mode:?} disabled");
        }
    }

    #[test]
    fn corner_style_switches_radii_between_rounded_and_sharp() {
        let r = Palette::for_mode_corners(ThemeMode::Dark, "#0078d7", CornerStyle::Rounded);
        assert!(r.tok.r_card > 0 && r.tok.r_pill > 0);
        assert_eq!(r.radius(12, 200, 100, 2.0), 24);

        let s = Palette::for_mode_corners(ThemeMode::Dark, "#0078d7", CornerStyle::Sharp);
        assert_eq!(s.tok.r_card, 0);
        assert_eq!(s.tok.r_input, 0);
        assert_eq!(s.tok.r_pill, 0);
        assert_eq!(s.radius(12, 200, 100, 2.0), 0);
    }
}
