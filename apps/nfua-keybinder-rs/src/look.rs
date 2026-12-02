//! Key Binder's two looks (gamer dark, gamer light) and `look.json` theme choice.
//! Exact 1:1 colour table with `nfua_keybinder/look.py`.

use crate::gate;
use nfua_common_rs::{paths, theme};
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::path::PathBuf;

pub const SETTINGS: [&str; 3] = ["follow", "dark", "light"];

pub fn setting_text(v: &str) -> &'static str {
    match v {
        "follow" => "Follow the apps setting",
        "light" => "Light",
        "dark" => "Dark",
        _ => "Follow the apps setting",
    }
}

#[derive(Debug, Clone, Copy)]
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
    let tmp = dst.with_extension("json.tmp");
    let body = serde_json::to_string_pretty(&json!({"theme": value})).map_err(|e| e.to_string())?;
    fs::write(&tmp, body).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &dst).map_err(|e| e.to_string())?;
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
    json!({
        "theme": mode,
        "theme_setting": ch,
        "theme_which": "apps",
        "theme_has_light": true,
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
