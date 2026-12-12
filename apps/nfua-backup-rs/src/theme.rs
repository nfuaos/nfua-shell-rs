//! Modern dark & light colour palette for Backup and Restore (`nfua-backup-rs`),
//! synchronized with `nfua_common_rs::theme` + `nfua_common_rs::modern_ui`
//! (`modern_palette`, Cozy Warm / Pastel `modern_colors`, accent, and `UiStyle`).

use std::path::Path;

use nfua_common_rs::config;
use nfua_common_rs::modern_ui::{self, ModernPaletteId, ModernTokens};
use nfua_common_rs::theme::{self as shell_theme, ThemeMode, ThemeTarget, UiStyle};
use serde_json::{Map, Value};

pub type Rgb = (u8, u8, u8);

/// Blend `a` toward `b` by `t` in `0.0..=1.0`.
pub fn mix_rgb(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    (
        (a.0 as f32 * inv + b.0 as f32 * t).round().clamp(0.0, 255.0) as u8,
        (a.1 as f32 * inv + b.1 as f32 * t).round().clamp(0.0, 255.0) as u8,
        (a.2 as f32 * inv + b.2 as f32 * t).round().clamp(0.0, 255.0) as u8,
    )
}

/// Resolve Code C `ModernTokens` honoring BOTH dark and light `modern_colors`
/// overrides with central polarity validation, auto-derived secondary slots, and WCAG invariants.
pub fn resolve_modern_tokens_with(
    palette: ModernPaletteId,
    is_light: bool,
    accent_hex: &str,
    overrides: &Map<String, Value>,
) -> ModernTokens {
    let mut tok = ModernTokens::for_palette(palette, is_light, accent_hex);
    tok.apply_overrides(overrides);
    tok
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub light: bool,
    pub ui_style: UiStyle,
    pub window: Rgb,
    pub menubar: Rgb,
    pub nav: Rgb,
    pub nav_hover: Rgb,
    pub nav_sel: Rgb,
    pub nav_sel_border: Rgb,
    pub nav_sel_text: Rgb,
    pub heading: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub text_disabled: Rgb,
    pub warn: Rgb,
    pub danger_bg: Rgb,
    pub danger_border: Rgb,
    pub good: Rgb,
    pub good_bg: Rgb,
    pub good_border: Rgb,
    pub amber: Rgb,
    pub amber_bg: Rgb,
    pub amber_border: Rgb,
    pub box_bg: Rgb,
    pub card_elevated: Rgb,
    pub card_elevated_hover: Rgb,
    pub box_line: Rgb,
    pub chip_bg: Rgb,
    pub chip_border: Rgb,
    pub bar_bg: Rgb,
    #[allow(dead_code)]
    pub bar_fill: Rgb,
    pub hover: Rgb,
    pub hover_list: Rgb,
    pub selected: Rgb,
    pub pressed: Rgb,
    pub line: Rgb,
    pub accent: Rgb,
    pub accent_ink: Rgb,
    pub accent_hover: Rgb,
    pub accent_pressed: Rgb,
    pub accent_bg: Rgb,
    pub accent_border: Rgb,
    #[allow(dead_code)]
    pub link: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_border: Rgb,
    pub button_border_hover: Rgb,
    pub button_border_disabled: Rgb,
    pub field: Rgb,
    pub field_text: Rgb,
    pub field_border: Rgb,
    pub field_border_focus: Rgb,
    pub list: Rgb,
    pub list_border: Rgb,
    pub box_border: Rgb,
    pub box_ctrl_bg: Rgb,
    pub box_disabled: Rgb,
    pub box_disabled_bg: Rgb,
    pub toggle_off: Rgb,
    pub toggle_knob: Rgb,
    pub toggle_off_knob: Rgb,
    pub seg_track: Rgb,
    pub seg_active: Rgb,
    pub scroll_track: Rgb,
    pub scroll_handle: Rgb,
    pub scroll_handle_hover: Rgb,
    pub dialog_bg: Rgb,
    pub dialog_strip: Rgb,
    pub dialog_strip_line: Rgb,
}

impl Palette {
    /// Logical corner radius in physical pixels honoring `UiStyle::Classic` (sharp `0`)
    /// vs `UiStyle::Modern` (rounded / full-pill when `modern_lpx >= 900.0`).
    #[inline]
    pub fn radius(&self, modern_lpx: f32, scale: f32) -> i32 {
        if self.ui_style == UiStyle::Classic {
            0
        } else if modern_lpx >= 900.0 {
            9999
        } else {
            (modern_lpx * scale).round() as i32
        }
    }

    pub fn from_tokens(tok: ModernTokens, ui_style: UiStyle) -> Self {
        let is_light = tok.is_light;
        let accent = tok.accent;
        let accent_ink = tok.accent_ink;
        let text_disabled = mix_rgb(tok.muted, tok.card, 0.45);

        let warn_base = if is_light {
            (0xc8, 0x1e, 0x1e)
        } else {
            tok.danger
        };
        let warn = shell_theme::ensure_visible_on_bg(warn_base, tok.card, 4.5);
        let danger_bg = mix_rgb(tok.card, warn, if is_light { 0.08 } else { 0.16 });
        let danger_border = mix_rgb(tok.border, warn, if is_light { 0.35 } else { 0.55 });

        let good_base = if is_light {
            (0x15, 0x80, 0x3d)
        } else {
            tok.success
        };
        let good = shell_theme::ensure_visible_on_bg(good_base, tok.card, 4.5);
        let good_bg = mix_rgb(tok.card, good, if is_light { 0.09 } else { 0.14 });
        let good_border = mix_rgb(tok.border, good, if is_light { 0.38 } else { 0.50 });

        let amber_base = if is_light {
            (0xb4, 0x53, 0x09)
        } else {
            tok.warning
        };
        let amber = shell_theme::ensure_visible_on_bg(amber_base, tok.card, 4.2);
        let amber_bg = mix_rgb(tok.card, amber, if is_light { 0.09 } else { 0.15 });
        let amber_border = mix_rgb(tok.border, amber, if is_light { 0.38 } else { 0.50 });

        let (nav_sel, nav_sel_border, nav_sel_text) = if is_light {
            (tok.card, tok.border, tok.text)
        } else {
            let sel = mix_rgb(tok.card, accent, 0.24);
            (sel, tok.border_strong, shell_theme::contrast_ink(sel))
        };

        let list = if is_light { tok.card } else { tok.sidebar };
        let selected = mix_rgb(list, accent, if is_light { 0.16 } else { 0.28 });
        let pressed = mix_rgb(tok.hover, tok.border_strong, if is_light { 0.30 } else { 0.25 });

        let accent_hover = if is_light {
            mix_rgb(accent, (0x00, 0x00, 0x00), 0.10)
        } else {
            mix_rgb(accent, (0xff, 0xff, 0xff), 0.14)
        };
        let accent_pressed = mix_rgb(accent, (0x00, 0x00, 0x00), if is_light { 0.22 } else { 0.16 });
        let accent_bg = tok.accent_soft;
        let accent_border = mix_rgb(tok.card, accent, if is_light { 0.35 } else { 0.50 });
        let link = shell_theme::ensure_visible_on_bg(
            if is_light {
                accent
            } else {
                mix_rgb(accent, (0xff, 0xff, 0xff), 0.35)
            },
            tok.card,
            4.5,
        );

        let card_elevated = if is_light {
            mix_rgb(tok.card, tok.sidebar, 0.42)
        } else {
            tok.card2
        };
        let card_elevated_hover = tok.hover;

        Self {
            light: is_light,
            ui_style,
            window: tok.canvas,
            menubar: tok.sidebar,
            nav: tok.sidebar,
            nav_hover: tok.hover,
            nav_sel,
            nav_sel_border,
            nav_sel_text,
            heading: tok.text,
            text: tok.text,
            text_dim: tok.muted,
            text_disabled,
            warn,
            danger_bg,
            danger_border,
            good,
            good_bg,
            good_border,
            amber,
            amber_bg,
            amber_border,
            box_bg: tok.card,
            card_elevated,
            card_elevated_hover,
            box_line: tok.border,
            chip_bg: tok.card2,
            chip_border: tok.border_strong,
            bar_bg: tok.card2,
            bar_fill: good,
            hover: tok.hover,
            hover_list: if is_light {
                mix_rgb(tok.card, tok.hover, 0.65)
            } else {
                tok.card2
            },
            selected,
            pressed,
            line: tok.border,
            accent,
            accent_ink,
            accent_hover,
            accent_pressed,
            accent_bg,
            accent_border,
            link,
            button: tok.card2,
            button_hover: tok.hover,
            button_border: tok.border_strong,
            button_border_hover: mix_rgb(tok.border_strong, tok.text, 0.25),
            button_border_disabled: tok.border,
            field: list,
            field_text: tok.text,
            field_border: tok.border,
            field_border_focus: accent,
            list,
            list_border: tok.border,
            box_border: tok.border_strong,
            box_ctrl_bg: list,
            box_disabled: tok.border_strong,
            box_disabled_bg: tok.card,
            toggle_off: tok.border_strong,
            toggle_knob: accent_ink,
            toggle_off_knob: modern_ui::toggle_off_knob(&tok),
            seg_track: tok.sidebar,
            seg_active: if is_light { tok.card } else { tok.card2 },
            scroll_track: tok.canvas,
            scroll_handle: if is_light { tok.border_strong } else { tok.border },
            scroll_handle_hover: if is_light { tok.muted } else { tok.border_strong },
            dialog_bg: tok.card,
            dialog_strip: tok.sidebar,
            dialog_strip_line: tok.border,
        }
    }

    #[allow(dead_code)]
    pub fn dark(accent: Rgb) -> Self {
        let hex = format!("#{:02x}{:02x}{:02x}", accent.0, accent.1, accent.2);
        Self::from_tokens(
            ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, &hex),
            UiStyle::Modern,
        )
    }

    #[allow(dead_code)]
    pub fn light(accent: Rgb) -> Self {
        let hex = format!("#{:02x}{:02x}{:02x}", accent.0, accent.1, accent.2);
        Self::from_tokens(
            ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, true, &hex),
            UiStyle::Modern,
        )
    }
}

fn resolve_palette_with(
    theme_path: &Path,
    setting: &str,
    force_override: Option<bool>,
    style_override: Option<UiStyle>,
    snap_override: Option<shell_theme::ThemeSnapshot>,
) -> Palette {
    let raw = config::read(theme_path);
    let (apps_mode, accent) = match snap_override {
        Some(snap) => (snap.mode(ThemeTarget::Apps), snap.accent),
        None => {
            let (file_apps, _file_shell, file_accent) = shell_theme::read_theme_from(theme_path);
            (file_apps, file_accent)
        }
    };
    let is_light = match force_override {
        Some(l) => l,
        None => match setting {
            "light" => true,
            "dark" => false,
            _ => apps_mode == ThemeMode::Light,
        },
    };
    let palette_id = raw
        .get("modern_palette")
        .and_then(Value::as_str)
        .and_then(ModernPaletteId::from_str_opt)
        .unwrap_or(ModernPaletteId::TitaniumNeon);
    let overrides = raw
        .get("modern_colors")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let style = style_override.unwrap_or_else(|| {
        raw.get("app_ui_styles")
            .and_then(Value::as_object)
            .and_then(|o| o.get("backup"))
            .and_then(Value::as_str)
            .and_then(UiStyle::from_str_opt)
            .or_else(|| {
                raw.get("ui_style")
                    .and_then(Value::as_str)
                    .and_then(UiStyle::from_str_opt)
            })
            .unwrap_or(UiStyle::Classic)
    });
    let tok = resolve_modern_tokens_with(palette_id, is_light, &accent, &overrides);
    Palette::from_tokens(tok, style)
}

/// Resolve palette from an explicit `shell/theme.json` path (pure helper for unit tests).
#[cfg(test)]
pub fn resolve_palette_from(
    theme_path: &Path,
    setting: &str,
    force_override: Option<bool>,
    style_override: Option<UiStyle>,
) -> Palette {
    resolve_palette_with(theme_path, setting, force_override, style_override, None)
}

/// Resolve effective light/dark mode, `modern_palette`, Cozy Warm / Pastel `modern_colors`,
/// accent, and `UiStyle` from live shell theme + app theme setting (`follow|light|dark`).
pub fn resolve_palette(setting: &str, force_override: Option<bool>) -> Palette {
    resolve_palette_with(
        &shell_theme::theme_file(),
        setting,
        force_override,
        Some(shell_theme::effective_ui_style("backup")),
        Some(shell_theme::current_theme()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::themes_gallery;
    use serde_json::json;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    #[test]
    fn palette_respects_dark_light_cozy_warm_and_ui_style() {
        let dir = std::env::temp_dir().join(format!(
            "nfua-backup-theme-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let tp = dir.join("theme.json");

        // 1. Warm Cream Cozy Warm (Light + Modern rounded + modern_colors)
        let warm = themes_gallery::find_theme("warm-cream").unwrap();
        let warm_json = json!({
            "apps": "light",
            "shell": "light",
            "accent": warm.accent_hex,
            "ui_style": "modern",
            "modern_palette": "titanium_neon",
            "modern_colors": warm.modern_colors_map(),
        });
        fs::write(&tp, serde_json::to_string_pretty(&warm_json).unwrap()).unwrap();
        let p_warm = resolve_palette_from(&tp, "follow", None, None);
        assert!(p_warm.light);
        assert_eq!(p_warm.ui_style, UiStyle::Modern);
        assert_eq!(p_warm.window, warm.surface_bg);
        assert_eq!(p_warm.box_bg, warm.card_bg);
        assert_eq!(p_warm.text, warm.text_fg);
        assert_eq!(p_warm.radius(12.0, 2.0), 24);
        assert_eq!(p_warm.radius(999.0, 2.0), 9999);

        // 2. Classic Sharp overrides radii to 0
        let sharp_json = json!({
            "apps": "dark",
            "shell": "dark",
            "accent": "#0078d7",
            "ui_style": "classic",
        });
        fs::write(&tp, serde_json::to_string_pretty(&sharp_json).unwrap()).unwrap();
        let p_sharp = resolve_palette_from(&tp, "follow", None, None);
        assert!(!p_sharp.light);
        assert_eq!(p_sharp.ui_style, UiStyle::Classic);
        assert_eq!(p_sharp.window, (0x06, 0x07, 0x09));
        assert_eq!(p_sharp.box_bg, (0x12, 0x15, 0x1c));
        assert_eq!(p_sharp.radius(12.0, 2.0), 0);
        assert_eq!(p_sharp.radius(999.0, 2.0), 0);

        // 3. Amber Dusk bright amber accent chooses legible dark accent_ink
        let amber = themes_gallery::find_theme("amber-dusk").unwrap();
        let amber_json = json!({
            "apps": "dark",
            "accent": amber.accent_hex,
            "ui_style": "modern",
            "modern_colors": amber.modern_colors_map(),
        });
        fs::write(&tp, serde_json::to_string_pretty(&amber_json).unwrap()).unwrap();
        let p_amber = resolve_palette_from(&tp, "follow", None, None);
        assert_eq!(p_amber.window, amber.surface_bg);
        assert_eq!(p_amber.accent_ink, (16, 16, 16));

        let _ = fs::remove_dir_all(&dir);
    }
}
