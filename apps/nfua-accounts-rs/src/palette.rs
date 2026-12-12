//! Official NFUA OS **C6 — Titanium Neon** Dark & Light palettes for `nfua-accounts-rs`,
//! built directly on `nfua_common_rs::modern_ui::{ModernTokens, mix_rgb}`.

use nfua_common_rs::config;
use nfua_common_rs::modern_ui::{mix_rgb, ModernTokens};
use nfua_common_rs::theme::{self, ThemeMode};
use serde_json::Value;
use std::env;
use std::path::Path;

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

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub light: bool,
    pub corners: CornerStyle,
    pub tok: ModernTokens,
    pub accent: (u8, u8, u8),
    pub accent_ink: (u8, u8, u8),
    pub accent_hover: (u8, u8, u8),
    pub accent_soft: (u8, u8, u8),
    pub danger_hover: (u8, u8, u8),
    pub window: (u8, u8, u8),
    pub text: (u8, u8, u8),
    pub text_dim: (u8, u8, u8),
    pub line: (u8, u8, u8),
    #[allow(dead_code)]
    pub border: (u8, u8, u8),
    pub hover: (u8, u8, u8),
    pub hover_list: (u8, u8, u8),
    pub button: (u8, u8, u8),
    pub button_hover: (u8, u8, u8),
    pub field: (u8, u8, u8),
    pub field_text: (u8, u8, u8),
    pub field_border: (u8, u8, u8),
    pub field_border_focus: (u8, u8, u8),
    pub dialog_strip: (u8, u8, u8),
    pub dialog_strip_line: (u8, u8, u8),
    pub tree_text: (u8, u8, u8),
    pub tree_sel: (u8, u8, u8),
    pub tree_sel_text: (u8, u8, u8),
    pub tb_hover_border: (u8, u8, u8),
    pub glyph: (u8, u8, u8),
    pub glyph_dim: (u8, u8, u8),
    pub paper: (u8, u8, u8),
    pub paper_line: (u8, u8, u8),
    pub blue: (u8, u8, u8),
    pub yellow: (u8, u8, u8),
    pub disabled_text: (u8, u8, u8),
    pub error_text: (u8, u8, u8),
    pub cp_page: (u8, u8, u8),
    pub cp_nav: (u8, u8, u8),
    pub cp_nav_line: (u8, u8, u8),
    pub cp_head: (u8, u8, u8),
    pub cp_text: (u8, u8, u8),
    pub cp_dim: (u8, u8, u8),
    pub cp_warn_bg: (u8, u8, u8),
    pub cp_warn_line: (u8, u8, u8),
    pub cp_addr: (u8, u8, u8),
    pub cp_addr_line: (u8, u8, u8),
    pub cp_busy_bg: (u8, u8, u8),
    pub cp_busy_line: (u8, u8, u8),
    pub tile_hover: (u8, u8, u8),
    pub red_bg: (u8, u8, u8),
    pub red_line: (u8, u8, u8),
    // Semantic role / status pills
    pub pill_admin_bg: (u8, u8, u8),
    pub pill_admin_fg: (u8, u8, u8),
    pub pill_std_bg: (u8, u8, u8),
    pub pill_std_fg: (u8, u8, u8),
    pub pill_signed_bg: (u8, u8, u8),
    pub pill_signed_fg: (u8, u8, u8),
    pub pill_warn_bg: (u8, u8, u8),
    pub pill_warn_fg: (u8, u8, u8),
    pub pill_danger_bg: (u8, u8, u8),
    pub pill_danger_fg: (u8, u8, u8),
}

impl Palette {
    #[cfg(test)]
    pub fn for_mode(mode: ThemeMode, accent_hex: &str) -> Self {
        Self::for_mode_corners(mode, accent_hex, CornerStyle::Rounded)
    }

    pub fn for_mode_corners(mode: ThemeMode, accent_hex: &str, corners: CornerStyle) -> Self {
        let light = mode == ThemeMode::Light;
        let tok = ModernTokens::from_mode_accent(light, accent_hex);
        Self::from_tokens_corners(tok, corners)
    }

    pub fn from_tokens_corners(mut tok: ModernTokens, corners: CornerStyle) -> Self {
        let light = tok.is_light;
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

        let disabled_text = mix_rgb(tok.muted, tok.card, if light { 0.36 } else { 0.44 });

        let (good_fg, warn_fg, danger_fg) = if light {
            (
                theme::ensure_visible_on_bg(mix_rgb(tok.success, (0, 0, 0), 0.30), tok.card, 4.5),
                theme::ensure_visible_on_bg(mix_rgb(tok.warning, (0, 0, 0), 0.34), tok.card, 4.5),
                theme::ensure_visible_on_bg(mix_rgb(tok.danger, (0, 0, 0), 0.12), tok.card, 4.5),
            )
        } else {
            (
                theme::ensure_visible_on_bg(tok.success, tok.card, 4.5),
                theme::ensure_visible_on_bg(tok.warning, tok.card, 4.5),
                theme::ensure_visible_on_bg(mix_rgb(tok.danger, (255, 255, 255), 0.18), tok.card, 4.5),
            )
        };

        let (pill_admin_bg, pill_admin_fg) = if light {
            let bg = mix_rgb(tok.card, accent, 0.14);
            let fg = theme::ensure_visible_on_bg(mix_rgb(accent, (0, 0, 0), 0.18), bg, 4.5);
            (bg, fg)
        } else {
            let bg = mix_rgb(tok.card, accent, 0.22);
            let fg = theme::ensure_visible_on_bg(mix_rgb(accent, (255, 255, 255), 0.24), bg, 4.5);
            (bg, fg)
        };
        let pill_std_bg = tok.card2;
        let pill_std_fg = theme::ensure_visible_on_bg(tok.muted, pill_std_bg, 4.5);
        let pill_signed_bg = mix_rgb(tok.card, tok.success, if light { 0.13 } else { 0.20 });
        let good_fg = theme::ensure_visible_on_bg(good_fg, pill_signed_bg, 4.5);
        let pill_warn_bg = mix_rgb(tok.card, tok.warning, if light { 0.14 } else { 0.20 });
        let warn_fg = theme::ensure_visible_on_bg(warn_fg, pill_warn_bg, 4.5);
        let pill_danger_bg = mix_rgb(tok.card, tok.danger, if light { 0.11 } else { 0.22 });
        let danger_fg = theme::ensure_visible_on_bg(danger_fg, pill_danger_bg, 4.5);

        let field = if light { tok.card } else { tok.card2 };
        let info_bg = mix_rgb(tok.card, accent, if light { 0.10 } else { 0.16 });
        let info_line = mix_rgb(tok.border, accent, if light { 0.45 } else { 0.55 });
        let red_bg = mix_rgb(tok.card, tok.danger, if light { 0.09 } else { 0.20 });
        let red_line = mix_rgb(tok.border, tok.danger, if light { 0.55 } else { 0.65 });

        Self {
            light,
            corners,
            tok,
            accent,
            accent_ink,
            accent_hover,
            accent_soft: tok.accent_soft,
            danger_hover,
            window: tok.canvas,
            text: tok.text,
            text_dim: tok.muted,
            line: tok.border,
            border: tok.border,
            hover: tok.hover,
            hover_list: tok.hover,
            button: tok.card2,
            button_hover: tok.hover,
            field,
            field_text: tok.text,
            field_border: tok.border_strong,
            field_border_focus: accent,
            dialog_strip: tok.sidebar,
            dialog_strip_line: tok.border,
            tree_text: tok.text,
            tree_sel: tok.accent_soft,
            tree_sel_text: tok.text,
            tb_hover_border: tok.border_strong,
            glyph: tok.text,
            glyph_dim: disabled_text,
            paper: tok.card,
            paper_line: tok.border_strong,
            blue: accent,
            yellow: tok.warning,
            disabled_text,
            error_text: danger_fg,
            cp_page: tok.canvas,
            cp_nav: tok.sidebar,
            cp_nav_line: tok.border,
            cp_head: tok.text,
            cp_text: tok.text,
            cp_dim: tok.muted,
            cp_warn_bg: red_bg,
            cp_warn_line: red_line,
            cp_addr: tok.sidebar,
            cp_addr_line: tok.border,
            cp_busy_bg: info_bg,
            cp_busy_line: info_line,
            tile_hover: tok.hover,
            red_bg,
            red_line,
            pill_admin_bg,
            pill_admin_fg,
            pill_std_bg,
            pill_std_fg,
            pill_signed_bg,
            pill_signed_fg: good_fg,
            pill_warn_bg,
            pill_warn_fg: warn_fg,
            pill_danger_bg,
            pill_danger_fg: danger_fg,
        }
    }

    /// Physical pixel radius for `r_lpx`, or `0` when `CornerStyle::Sharp` is active.
    pub fn radius(&self, r_lpx: i32, w: i32, h: i32, scale: f32) -> i32 {
        if self.corners.is_sharp() {
            0
        } else {
            ModernTokens::radius_px(r_lpx, w, h, scale)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn corner_style_zeroes_radii_in_sharp_mode() {
        let rounded = Palette::for_mode_corners(ThemeMode::Dark, "#0078d7", CornerStyle::Rounded);
        assert!(rounded.tok.r_card > 0);
        assert!(rounded.tok.r_pill > 0);
        assert_eq!(rounded.radius(12, 200, 100, 2.0), 24);

        let sharp = Palette::for_mode_corners(ThemeMode::Dark, "#0078d7", CornerStyle::Sharp);
        assert_eq!(sharp.tok.r_card, 0);
        assert_eq!(sharp.tok.r_input, 0);
        assert_eq!(sharp.tok.r_pill, 0);
        assert_eq!(sharp.tok.r_window, 0);
        assert_eq!(sharp.radius(12, 200, 100, 2.0), 0);
    }

    #[test]
    fn corner_style_reads_theme_json_variants() {
        let dir = env::temp_dir().join(format!("nfua-acc-corner-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let tf = dir.join("theme.json");

        assert_eq!(CornerStyle::from_theme_file(&tf, "accounts"), CornerStyle::Rounded);
        fs::write(&tf, r#"{"ui_style":"classic"}"#).unwrap();
        assert_eq!(CornerStyle::from_theme_file(&tf, "accounts"), CornerStyle::Sharp);
        fs::write(&tf, r#"{"ui_style":"classic","corner_style":"rounded"}"#).unwrap();
        assert_eq!(CornerStyle::from_theme_file(&tf, "accounts"), CornerStyle::Rounded);
        fs::write(&tf, r#"{"ui_style":"modern","app_ui_styles":{"accounts":"classic"}}"#).unwrap();
        assert_eq!(CornerStyle::from_theme_file(&tf, "accounts"), CornerStyle::Sharp);

        let _ = fs::remove_dir_all(&dir);
    }
}
