//! Key Binder's two looks (gamer dark, gamer light) and `look.json` theme choice.
//! Exact 1:1 colour table with `nfua_keybinder/look.py`.

use crate::gate;
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::modern_ui::{self, ModernPaletteId, ModernTokens};
use nfua_common_rs::{config, paths, theme::{self, ThemeMode}};
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::path::PathBuf;

pub const SETTINGS: [&str; 3] = ["follow", "dark", "light"];

pub fn setting_text(v: &str) -> &'static str {
    match v {
        "follow" => "Follow the apps setting",
        "light" => i18n::t(MsgKey::Light),
        "dark" => i18n::t(MsgKey::Dark),
        _ => "Follow the apps setting",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub is_light: bool,
    pub bg: (u8, u8, u8),
    pub board: (u8, u8, u8),
    pub board_line: (u8, u8, u8),
    pub key_top: (u8, u8, u8),
    pub key_bottom: (u8, u8, u8),
    pub key_edge: (u8, u8, u8),
    pub key_edge_hi: (u8, u8, u8),
    pub text: (u8, u8, u8),
    pub text_dim: (u8, u8, u8),
    pub text_count: (u8, u8, u8),
    pub hover: (u8, u8, u8),
    pub select: (u8, u8, u8),
    pub search: (u8, u8, u8),
    pub layer_mod: (u8, u8, u8),
    pub conflict: (u8, u8, u8),
    pub missing: (u8, u8, u8),
    pub remap_text: (u8, u8, u8),
    pub program: (u8, u8, u8),
    pub shell: (u8, u8, u8),
    pub window: (u8, u8, u8),
    pub remap: (u8, u8, u8),
    pub disabled: (u8, u8, u8),
    pub alt_row: (u8, u8, u8),
    pub sel_row: (u8, u8, u8),
    pub tooltip_bg: (u8, u8, u8),
    pub mod_on_bg: (u8, u8, u8),
    pub mod_on_alpha: u8,
    pub on_checked: (u8, u8, u8),
    pub shade_alpha: u8,
    pub corner_alpha: u8,
    pub board_alpha: u8,
    pub veil_alpha: u8,
}

impl Palette {
    pub fn kind_color(&self, kind: &str) -> (u8, u8, u8) {
        match kind {
            "program" => self.program,
            "shell" => self.shell,
            "window" => self.window,
            "remap" => self.remap,
            "disabled" => self.disabled,
            _ => self.program,
        }
    }

    pub fn mode_name(&self) -> &'static str {
        if self.is_light {
            "light"
        } else {
            "dark"
        }
    }
}

pub const DARK: Palette = Palette {
    is_light: false,
    bg: (0x09, 0x0b, 0x10),
    board: (0x0f, 0x12, 0x1a),
    board_line: (0x1c, 0x22, 0x30),
    key_top: (0x23, 0x2a, 0x38),
    key_bottom: (0x17, 0x1c, 0x26),
    key_edge: (0x2d, 0x35, 0x46),
    key_edge_hi: (0x3a, 0x44, 0x58),
    text: (0xd5, 0xde, 0xef),
    text_dim: (0x66, 0x72, 0x8a),
    text_count: (0xff, 0xff, 0xff),
    hover: (0x55, 0x62, 0x7e),
    select: (0x00, 0xff, 0xc6),
    search: (0xff, 0xd2, 0x3f),
    layer_mod: (0x00, 0xb8, 0xff),
    conflict: (0xff, 0x3b, 0x5c),
    missing: (0xff, 0x3b, 0x5c),
    remap_text: (0xff, 0x6f, 0xa5),
    program: (0x22, 0xc7, 0xff),
    shell: (0xb2, 0x6b, 0xff),
    window: (0xff, 0xb0, 0x20),
    remap: (0xff, 0x4f, 0x8b),
    disabled: (0x6b, 0x73, 0x85),
    alt_row: (0x12, 0x16, 0x21),
    sel_row: (0x1d, 0x3a, 0x4a),
    tooltip_bg: (0x15, 0x1a, 0x24),
    mod_on_bg: (0x00, 0xb8, 0xff),
    mod_on_alpha: 64,
    on_checked: (0xff, 0xff, 0xff),
    shade_alpha: 150,
    corner_alpha: 110,
    board_alpha: 170,
    veil_alpha: 150,
};

pub const LIGHT: Palette = Palette {
    is_light: true,
    bg: (0xe8, 0xec, 0xf3),
    board: (0xf7, 0xf9, 0xfc),
    board_line: (0xc5, 0xcd, 0xda),
    key_top: (0xff, 0xff, 0xff),
    key_bottom: (0xe2, 0xe7, 0xef),
    key_edge: (0xa2, 0xad, 0xbf),
    key_edge_hi: (0x97, 0xa3, 0xb6),
    text: (0x11, 0x17, 0x22),
    text_dim: (0x56, 0x60, 0x74),
    text_count: (0x0b, 0x0f, 0x17),
    hover: (0x76, 0x83, 0x9c),
    select: (0x00, 0x8a, 0x6c),
    search: (0x8a, 0x63, 0x00),
    layer_mod: (0x00, 0x6c, 0xb0),
    conflict: (0xd1, 0x12, 0x3a),
    missing: (0xd1, 0x12, 0x3a),
    remap_text: (0xc2, 0x18, 0x5b),
    program: (0x00, 0x72, 0xb8),
    shell: (0x7a, 0x2e, 0xe0),
    window: (0xa3, 0x5a, 0x00),
    remap: (0xc8, 0x12, 0x4f),
    disabled: (0x64, 0x6d, 0x80),
    alt_row: (0xee, 0xf1, 0xf6),
    sel_row: (0xcf, 0xe9, 0xf7),
    tooltip_bg: (0xff, 0xff, 0xff),
    mod_on_bg: (0x00, 0x6c, 0xb0),
    mod_on_alpha: 36,
    on_checked: (0x11, 0x17, 0x22),
    shade_alpha: 120,
    corner_alpha: 120,
    board_alpha: 200,
    veil_alpha: 170,
};

pub fn palette_for(mode: &str) -> Palette {
    if mode.eq_ignore_ascii_case("light") {
        LIGHT
    } else {
        DARK
    }
}

fn color_is_light(rgb: (u8, u8, u8)) -> bool {
    (u32::from(rgb.0) * 299 + u32::from(rgb.1) * 587 + u32::from(rgb.2) * 114) >= 128_000
}

fn ensure_dual(fg: (u8, u8, u8), bg1: (u8, u8, u8), bg2: (u8, u8, u8), min_ratio: f64) -> (u8, u8, u8) {
    let mut c = theme::ensure_visible_on_bg(fg, bg1, min_ratio);
    if theme::contrast_ratio_rgb(c, bg2) >= min_ratio {
        return c;
    }
    let darker_target = !color_is_light(bg1) && !color_is_light(bg2);
    let end = if darker_target { (255u8, 255u8, 255u8) } else { (0u8, 0u8, 0u8) };
    for step in 1..=20 {
        let t = (step as f32) / 20.0;
        let cand = modern_ui::mix_rgb(c, end, t);
        if theme::contrast_ratio_rgb(cand, bg1) >= min_ratio
            && theme::contrast_ratio_rgb(cand, bg2) >= min_ratio
        {
            return cand;
        }
        c = cand;
    }
    c
}

/// Resolve [`ModernTokens`] from a `theme.json` object, supporting both light and dark
/// Cozy Warm (`Warm Cream`, `Latte Linen`, `Amber Dusk`) and Pastel Soft `modern_colors`.
pub fn tokens_from_theme_map(
    map: &serde_json::Map<String, Value>,
    is_light: bool,
    accent_hex: &str,
) -> ModernTokens {
    let palette_id = map
        .get("modern_palette")
        .and_then(Value::as_str)
        .and_then(ModernPaletteId::from_str_opt)
        .unwrap_or(ModernPaletteId::TitaniumNeon);
    let mut tok = ModernTokens::for_palette(palette_id, is_light, accent_hex);
    if let Some(overrides) = map.get("modern_colors").and_then(Value::as_object) {
        tok.apply_overrides(overrides);
    }
    tok
}

/// Convert [`ModernTokens`] into a Key Binder [`Palette`] preserving tactile keycap depth
/// and strict WCAG contrast ratios across Cozy Warm, Dark, and Light presets.
pub fn palette_from_modern_tokens(tok: &ModernTokens) -> Palette {
    let base = if tok.is_light { LIGHT } else { DARK };
    let bg = tok.canvas;
    let board = tok.card;
    let board_line = tok.border;
    let (key_top, key_bottom, key_edge, key_edge_hi, alt_row, sel_row, tooltip_bg) = if tok.is_light {
        (
            modern_ui::mix_rgb(tok.card, (255, 255, 255), 0.72),
            modern_ui::mix_rgb(tok.canvas, tok.border, 0.45),
            modern_ui::mix_rgb(tok.border_strong, tok.text, 0.08),
            modern_ui::mix_rgb(tok.border_strong, tok.text, 0.16),
            modern_ui::mix_rgb(tok.card, tok.canvas, 0.60),
            modern_ui::mix_rgb(tok.card, tok.accent, 0.18),
            tok.card,
        )
    } else {
        (
            modern_ui::mix_rgb(tok.card2, tok.text, 0.06),
            modern_ui::mix_rgb(tok.canvas, tok.card, 0.65),
            tok.border,
            tok.border_strong,
            modern_ui::mix_rgb(tok.card, tok.canvas, 0.45),
            modern_ui::mix_rgb(tok.card, tok.accent, 0.28),
            tok.card2,
        )
    };
    let text = ensure_dual(tok.text, board, key_bottom, 4.5);
    let text_dim = ensure_dual(tok.muted, board, key_bottom, 4.5);
    let text_count = if tok.is_light {
        ensure_dual((0x0b, 0x0f, 0x17), board, key_bottom, 7.0)
    } else {
        (0xff, 0xff, 0xff)
    };
    let hover = modern_ui::mix_rgb(key_edge_hi, text, 0.25);
    let select = ensure_dual(tok.accent, board, bg, 3.5);
    let mod_on_bg = tok.accent;
    let mod_on_alpha = if tok.is_light { 38 } else { 64 };
    let btn_blend = modern_ui::mix_rgb(bg, mod_on_bg, f32::from(mod_on_alpha) / 255.0);
    let on_checked = ensure_dual(tok.text, btn_blend, bg, 4.5);
    let layer_mod = ensure_dual(base.layer_mod, board, key_bottom, 4.5);
    let search = ensure_dual(
        modern_ui::mix_rgb(base.search, tok.warning, 0.45),
        board,
        key_bottom,
        4.5,
    );
    let conflict = ensure_dual(
        modern_ui::mix_rgb(base.conflict, tok.danger, 0.45),
        board,
        key_bottom,
        4.5,
    );
    let missing = conflict;
    let remap_text = ensure_dual(base.remap_text, board, key_bottom, 4.5);
    let program = ensure_dual(
        modern_ui::mix_rgb(base.program, tok.accent, 0.35),
        board,
        key_bottom,
        4.5,
    );
    let shell = ensure_dual(base.shell, board, key_bottom, 4.5);
    let window = ensure_dual(
        modern_ui::mix_rgb(base.window, tok.warning, 0.35),
        board,
        key_bottom,
        4.5,
    );
    let remap = ensure_dual(base.remap, board, key_bottom, 4.5);
    let disabled = text_dim;

    Palette {
        is_light: tok.is_light,
        bg,
        board,
        board_line,
        key_top,
        key_bottom,
        key_edge,
        key_edge_hi,
        text,
        text_dim,
        text_count,
        hover,
        select,
        search,
        layer_mod,
        conflict,
        missing,
        remap_text,
        program,
        shell,
        window,
        remap,
        disabled,
        alt_row,
        sel_row,
        tooltip_bg,
        mod_on_bg,
        mod_on_alpha,
        on_checked,
        shade_alpha: base.shade_alpha,
        corner_alpha: base.corner_alpha,
        board_alpha: base.board_alpha,
        veil_alpha: base.veil_alpha,
    }
}

fn should_harmonize_modern(map: &serde_json::Map<String, Value>, target_is_light: bool) -> bool {
    if let Some(ov) = map.get("modern_colors").and_then(Value::as_object) {
        if !ov.is_empty() {
            let ov_light = ov
                .get("canvas")
                .or_else(|| ov.get("card"))
                .and_then(Value::as_str)
                .and_then(theme::hex_to_rgb)
                .map(color_is_light);
            if ov_light == Some(target_is_light) {
                return true;
            }
        }
    }
    if map
        .get("ui_style")
        .and_then(Value::as_str)
        .and_then(theme::UiStyle::from_str_opt)
        .is_some_and(|s| s.is_modern())
    {
        return true;
    }
    if map
        .get("modern_palette")
        .and_then(Value::as_str)
        .and_then(ModernPaletteId::from_str_opt)
        .is_some_and(|p| p != ModernPaletteId::TitaniumNeon)
    {
        return true;
    }
    if map
        .get("accent")
        .and_then(Value::as_str)
        .and_then(theme::parse_hex)
        .is_some_and(|a| !a.eq_ignore_ascii_case(theme::DEFAULT_ACCENT))
    {
        return true;
    }
    false
}

/// Resolve the active [`Palette`] purely from a parsed `theme.json` map, optional env override,
/// saved user setting (`choice`), and optional `--theme` flag (`forced`).
pub fn effective_palette_from(
    map: &serde_json::Map<String, Value>,
    env_shell_theme: Option<&str>,
    choice: Option<&str>,
    forced: Option<&str>,
) -> Palette {
    if let Some(f) = forced {
        if f.eq_ignore_ascii_case("light") {
            return LIGHT;
        }
        if f.eq_ignore_ascii_case("dark") {
            return DARK;
        }
    }
    let ch = choice.unwrap_or("follow");
    if ch == "dark" || ch == "light" {
        return palette_for(ch);
    }
    let env_mode = env_shell_theme.and_then(theme::ThemeMode::from_str_opt);
    let file_mode = map
        .get("apps")
        .and_then(Value::as_str)
        .and_then(theme::ThemeMode::from_str_opt);
    let mode = env_mode.or(file_mode).unwrap_or(ThemeMode::Dark);
    let is_light = mode == ThemeMode::Light;
    if !should_harmonize_modern(map, is_light) {
        return if is_light { LIGHT } else { DARK };
    }
    let accent = map
        .get("accent")
        .and_then(Value::as_str)
        .and_then(theme::parse_hex)
        .unwrap_or_else(|| theme::DEFAULT_ACCENT.to_string());
    let tokens = tokens_from_theme_map(map, is_light, &accent);
    palette_from_modern_tokens(&tokens)
}

/// Resolve the active [`Palette`], harmonizing with NFUA 5.0 Cozy Warm / Modern `theme.json`
/// whenever Key Binder is set to Follow Shell / Apps (`"follow"`).
pub fn effective_palette(choice: Option<&str>, forced: Option<&str>) -> Palette {
    let ch = choice.map(String::from).unwrap_or_else(setting);
    let env_mode = env::var("NFUA_SHELL_THEME").ok();
    let map = config::read(&theme::theme_file());
    effective_palette_from(&map, env_mode.as_deref(), Some(&ch), forced)
}

pub fn config_dir() -> PathBuf {
    paths::config_dir("keybinder").unwrap_or_else(|_| paths::xdg_base(paths::XdgKind::Config).join("nfua/keybinder"))
}

pub fn settings_file() -> PathBuf {
    config_dir().join("look.json")
}

/// User's saved choice: `"follow"` (default), `"dark"`, or `"light"`.
pub fn setting() -> String {
    if let Ok(raw) = fs::read_to_string(settings_file()) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(t) = v.get("theme").and_then(Value::as_str) {
                if SETTINGS.contains(&t) {
                    return t.to_string();
                }
            }
        }
    }
    "follow".to_string()
}

pub fn save_setting(value: &str) -> Result<String, String> {
    if !SETTINGS.contains(&value) {
        return Err(format!("theme must be one of {}", SETTINGS.join(", ")));
    }
    let (ok, why) = gate::writes_allowed(false);
    if !ok {
        return Err(why);
    }
    let dir = config_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let dst = settings_file();
    let body = serde_json::to_string_pretty(&json!({"theme": value})).map_err(|e| e.to_string())?;
    crate::store::durable_write(&dst, &body).map_err(|e| e.to_string())?;
    Ok(value.to_string())
}

/// Effective mode (`"dark"` or `"light"`) for `choice` (None = read `look.json`).
pub fn wanted(choice: Option<&str>) -> &'static str {
    let c = choice.map(String::from).unwrap_or_else(setting);
    match c.as_str() {
        "dark" => "dark",
        "light" => "light",
        _ => {
            if let Ok(env_mode) = env::var("NFUA_SHELL_THEME") {
                if env_mode.eq_ignore_ascii_case("light") {
                    return "light";
                }
                if env_mode.eq_ignore_ascii_case("dark") {
                    return "dark";
                }
            }
            let (apps_mode, _, _) = theme::read_theme_from(&theme::theme_file());
            apps_mode.as_str()
        }
    }
}

pub fn status_fields() -> Value {
    let ch = setting();
    let mode = wanted(Some(&ch));
    let pal = effective_palette(Some(&ch), None);
    let bg_hex = format!("#{:02x}{:02x}{:02x}", pal.bg.0, pal.bg.1, pal.bg.2);
    let sel_hex = format!("#{:02x}{:02x}{:02x}", pal.select.0, pal.select.1, pal.select.2);
    json!({
        "theme": mode,
        "theme_setting": ch,
        "theme_which": "apps",
        "theme_has_light": true,
        "theme_bg": bg_hex,
        "theme_accent": sel_hex,
    })
}

#[cfg(test)]
pub fn wcag_contrast_rgb(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
    let lum = |c: (u8, u8, u8)| -> f64 {
        let lin = |ch: u8| {
            let v = f64::from(ch) / 255.0;
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(c.0) + 0.7152 * lin(c.1) + 0.0722 * lin(c.2)
    };
    let la = lum(a);
    let lb = lum(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}
