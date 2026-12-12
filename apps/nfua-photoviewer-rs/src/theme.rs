//! Exact 1:1 palette (`ui.py` PAIRS), configuration (`wire.py`), CLI `KeyTable`, and
//! display formatting helpers for `nfua-photoviewer-rs`.

use std::env;
use std::path::{Path, PathBuf};

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::theme::{self as shell_theme, ThemeMode};
use serde_json::{json, Map, Value};

pub type Rgb = (u8, u8, u8);

pub const APP_NAME: &str = "nfua-photoviewer";
pub const WINDOW_TITLE_BASE: &str = "Photo Viewer";
pub const PT_TO_PX: f32 = 96.0 / 72.0;

/// Exact color palette matching `nfua-photoviewer/ui.py` `PAIRS`.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    pub bg: Rgb,
    pub full: Rgb,
    pub bar: Rgb,
    pub line: Rgb,
    pub hover: Rgb,
    pub press: Rgb,
    pub text: Rgb,
    pub dim: Rgb,
    pub grey: Rgb,
    pub off: Rgb,
    pub accent: Rgb,
    pub accent_hi: Rgb,
    pub accent_lo: Rgb,
    pub on_accent: Rgb,
    pub round_off: Rgb,
    pub red: Rgb,
    pub sep: Rgb,
    pub empty: Rgb,
    pub warn: Rgb,
    pub sl_border: Rgb,
    pub sl_track: Rgb,
    pub sl_thumb: Rgb,
    pub chk_a: Rgb,
    pub chk_b: Rgb,
    pub panel: Rgb,
    pub panel_head: Rgb,
    pub panel_key: Rgb,
    pub link: Rgb,
    pub hist_bg: Rgb,
    pub hist_grid: Rgb,
    pub hist_edge: Rgb,
    pub strip: Rgb,
    pub strip_sel: Rgb,
    pub strip_hov: Rgb,
    pub strip_glyph: Rgb,
    pub btn: Rgb,
    pub btn_border: Rgb,
    pub btn_hover: Rgb,
    pub btn_hover_border: Rgb,
    pub menu_border: Rgb,
}

fn clamp_u8(v: f32) -> u8 {
    v.round().clamp(0.0, 255.0) as u8
}

fn shift_rgb(c: Rgb, delta: f32) -> Rgb {
    if delta >= 0.0 {
        (
            clamp_u8(c.0 as f32 + (255.0 - c.0 as f32) * delta),
            clamp_u8(c.1 as f32 + (255.0 - c.1 as f32) * delta),
            clamp_u8(c.2 as f32 + (255.0 - c.2 as f32) * delta),
        )
    } else {
        let f = (1.0 + delta).max(0.0);
        (
            clamp_u8(c.0 as f32 * f),
            clamp_u8(c.1 as f32 * f),
            clamp_u8(c.2 as f32 * f),
        )
    }
}

impl Palette {
    pub fn dark(accent_override: Option<Rgb>) -> Self {
        let default_accent = (0x00, 0x78, 0xd7);
        // Play button, slider fills and selection frames sit on `bar` (#2b2b2b).
        let accent = shell_theme::ensure_visible_on_bg(
            accent_override.unwrap_or(default_accent),
            (0x2b, 0x2b, 0x2b),
            3.0,
        );
        let (accent_hi, accent_lo) = if accent == default_accent {
            ((0x1a, 0x8a, 0xe6), (0x00, 0x5f, 0xae))
        } else {
            (shift_rgb(accent, 0.12), shift_rgb(accent, -0.20))
        };
        Self {
            dark: true,
            bg: (0x20, 0x20, 0x20),
            full: (0x00, 0x00, 0x00),
            bar: (0x2b, 0x2b, 0x2b),
            line: (0x3c, 0x3c, 0x3c),
            hover: (0x41, 0x41, 0x41),
            press: (0x5a, 0x5a, 0x5a),
            text: (0xff, 0xff, 0xff),
            dim: (0xc8, 0xc8, 0xc8),
            grey: (0x7a, 0x7a, 0x7a),
            off: (0x5c, 0x5c, 0x5c),
            accent,
            accent_hi,
            accent_lo,
            on_accent: shell_theme::contrast_ink(accent),
            round_off: (0x3a, 0x3a, 0x3a),
            red: (0xe8, 0x11, 0x23),
            sep: (0x4a, 0x4a, 0x4a),
            empty: (0x6d, 0x6d, 0x6d),
            warn: (0xfc, 0xd1, 0x16),
            sl_border: (0x76, 0x76, 0x76),
            sl_track: (0x5a, 0x5a, 0x5a),
            sl_thumb: (0xd9, 0xd9, 0xd9),
            chk_a: (0x2e, 0x2e, 0x2e),
            chk_b: (0x3d, 0x3d, 0x3d),
            panel: (0x26, 0x26, 0x26),
            panel_head: (0x9a, 0x9a, 0x9a),
            panel_key: (0xa8, 0xa8, 0xa8),
            link: (0x4c, 0xc2, 0xff),
            hist_bg: (0x1b, 0x1b, 0x1b),
            hist_grid: (0x3a, 0x3a, 0x3a),
            hist_edge: (0xeb, 0xeb, 0xeb),
            strip: (0x1c, 0x1c, 0x1c),
            strip_sel: (0x3d, 0x3d, 0x3d),
            strip_hov: (0x2f, 0x2f, 0x2f),
            strip_glyph: (0x5a, 0x5a, 0x5a),
            btn: (0x33, 0x33, 0x33),
            btn_border: (0x9b, 0x9b, 0x9b),
            btn_hover: (0x3d, 0x3d, 0x3d),
            btn_hover_border: (0xd6, 0xd6, 0xd6),
            menu_border: (0xa0, 0xa0, 0xa0),
        }
    }

    pub fn light(accent_override: Option<Rgb>) -> Self {
        let default_accent = (0x00, 0x78, 0xd7);
        // Darkest light-mode surface the accent is drawn on is the window `bg` (#e6e6e6).
        let accent = shell_theme::ensure_visible_on_bg(
            accent_override.unwrap_or(default_accent),
            (0xe6, 0xe6, 0xe6),
            3.0,
        );
        let (accent_hi, accent_lo) = if accent == default_accent {
            ((0x1a, 0x8a, 0xe6), (0x00, 0x5a, 0x9e))
        } else {
            (shift_rgb(accent, 0.12), shift_rgb(accent, -0.22))
        };
        Self {
            dark: false,
            bg: (0xe6, 0xe6, 0xe6),
            full: (0x00, 0x00, 0x00),
            bar: (0xf0, 0xf0, 0xf0),
            line: (0xd0, 0xd0, 0xd0),
            hover: (0xd6, 0xe8, 0xf9),
            press: (0xb3, 0xd4, 0xf1),
            text: (0x00, 0x00, 0x00),
            dim: (0x4a, 0x4a, 0x4a),
            grey: (0x66, 0x66, 0x66),
            off: (0x8a, 0x8a, 0x8a),
            accent,
            accent_hi,
            accent_lo,
            on_accent: shell_theme::contrast_ink(accent),
            round_off: (0xc8, 0xc8, 0xc8),
            red: (0xc5, 0x0f, 0x1f),
            sep: (0xc4, 0xc4, 0xc4),
            empty: (0x7a, 0x7a, 0x7a),
            warn: (0xb0, 0x7d, 0x00),
            sl_border: (0x8c, 0x8c, 0x8c),
            sl_track: (0xc4, 0xc4, 0xc4),
            sl_thumb: (0x6e, 0x6e, 0x6e),
            chk_a: (0xff, 0xff, 0xff),
            chk_b: (0xd4, 0xd4, 0xd4),
            panel: (0xf7, 0xf7, 0xf7),
            panel_head: (0x55, 0x55, 0x55),
            panel_key: (0x55, 0x55, 0x55),
            link: (0x00, 0x66, 0xcc),
            hist_bg: (0xff, 0xff, 0xff),
            hist_grid: (0xd4, 0xd4, 0xd4),
            hist_edge: (0x3a, 0x3a, 0x3a),
            strip: (0xe9, 0xe9, 0xe9),
            strip_sel: (0xc9, 0xdf, 0xf5),
            strip_hov: (0xdc, 0xeb, 0xf9),
            strip_glyph: (0x9a, 0x9a, 0x9a),
            btn: (0xe1, 0xe1, 0xe1),
            btn_border: (0xad, 0xad, 0xad),
            btn_hover: (0xe5, 0xf1, 0xfb),
            btn_hover_border: accent,
            menu_border: (0x8c, 0x8c, 0x8c),
        }
    }

    pub fn from_shell(mode_override: Option<ThemeMode>) -> Self {
        let snap = shell_theme::current_theme();
        let mode = mode_override.unwrap_or(snap.apps_mode);
        let accent = shell_theme::hex_to_rgb(&snap.accent);
        match mode {
            ThemeMode::Light => Self::light(accent),
            ThemeMode::Dark => Self::dark(accent),
        }
    }
}

/// Config path matching `wire.py`: `$NFUA_PHOTOVIEWER_CONFIG` or `~/.config/nfua/photoviewer/config.json`.
pub fn config_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_PHOTOVIEWER_CONFIG") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::app_dir(XdgKind::Config, "photoviewer")
        .map(|d| d.join("config.json"))
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua/photoviewer/config.json"))
}

/// Socket path matching `wire.py`: `$NFUA_PHOTOVIEWER_SERVER` or `$XDG_RUNTIME_DIR/nfua-photoviewer-<uid>.sock`.
pub fn socket_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_PHOTOVIEWER_SERVER") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    nfua_common_rs::ipc::socket_path(APP_NAME, false)
}

#[derive(Debug, Clone)]
pub struct ViewerConfig {
    pub transparency: String,
    pub keep_zoom: bool,
    pub smooth_zoom: bool,
    pub info_panel: bool,
    pub filmstrip: bool,
    pub show_videos: bool,
    pub shuffle: bool,
    pub loop_show: bool,
    pub ask_lossy: bool,
    pub resident: bool,
    pub slideshow_speed: i64,
    pub targets: Vec<String>,
    pub geometry: Option<[i32; 4]>,
    pub maximized: bool,
}

impl Default for ViewerConfig {
    fn default() -> Self {
        Self {
            transparency: "checker".to_string(),
            keep_zoom: false,
            smooth_zoom: true,
            info_panel: false,
            filmstrip: false,
            show_videos: true,
            shuffle: false,
            loop_show: true,
            ask_lossy: true,
            resident: true,
            slideshow_speed: 4000,
            targets: Vec::new(),
            geometry: None,
            maximized: false,
        }
    }
}

impl ViewerConfig {
    pub fn load(path: &Path) -> Self {
        let mut cfg = Self::default();
        let map = config::read(path);
        cfg.apply_map(&map);
        cfg
    }

    pub fn apply_map(&mut self, map: &Map<String, Value>) {
        if let Some(s) = map.get("transparency").and_then(Value::as_str) {
            if matches!(s, "checker" | "dark" | "light") {
                self.transparency = s.to_string();
            }
        }
        if let Some(b) = map.get("keep_zoom").and_then(Value::as_bool) {
            self.keep_zoom = b;
        }
        if let Some(b) = map.get("smooth_zoom").and_then(Value::as_bool) {
            self.smooth_zoom = b;
        }
        if let Some(b) = map.get("info_panel").and_then(Value::as_bool) {
            self.info_panel = b;
        }
        if let Some(b) = map.get("filmstrip").and_then(Value::as_bool) {
            self.filmstrip = b;
        }
        if let Some(b) = map.get("show_videos").and_then(Value::as_bool) {
            self.show_videos = b;
        }
        if let Some(b) = map.get("shuffle").and_then(Value::as_bool) {
            self.shuffle = b;
        }
        if let Some(b) = map.get("loop").and_then(Value::as_bool) {
            self.loop_show = b;
        }
        if let Some(b) = map.get("ask_lossy").and_then(Value::as_bool) {
            self.ask_lossy = b;
        }
        if let Some(b) = map.get("resident").and_then(Value::as_bool) {
            self.resident = b;
        }
        if let Some(v) = map.get("slideshow_speed").and_then(Value::as_i64) {
            self.slideshow_speed = v.clamp(500, 60000);
        }
        if let Some(arr) = map.get("targets").and_then(Value::as_array) {
            let mut out = Vec::new();
            for item in arr {
                if let Some(s) = item.as_str() {
                    if !s.is_empty() && s.starts_with('/') && !out.contains(&s.to_string()) {
                        out.push(s.to_string());
                        if out.len() >= 9 {
                            break;
                        }
                    }
                }
            }
            self.targets = out;
        }
        if let Some(arr) = map.get("geometry").and_then(Value::as_array) {
            if arr.len() == 4 {
                if let (Some(x), Some(y), Some(w), Some(h)) = (
                    arr[0].as_i64(),
                    arr[1].as_i64(),
                    arr[2].as_i64(),
                    arr[3].as_i64(),
                ) {
                    // `as i32` would wrap a corrupt 2^32-ish width into a negative one: only
                    // accept values that fit, within a sane 64k logical-pixel bound.
                    let fits = |v: i64, lo: i64| (lo..=65_535).contains(&v);
                    if fits(w, 320) && fits(h, 240) && fits(x, -65_535) && fits(y, -65_535) {
                        self.geometry = Some([x as i32, y as i32, w as i32, h as i32]);
                    }
                }
            }
        }
        if let Some(b) = map.get("maximized").and_then(Value::as_bool) {
            self.maximized = b;
        }
    }

    pub fn to_settings_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("transparency".into(), json!(self.transparency));
        m.insert("keep_zoom".into(), json!(self.keep_zoom));
        m.insert("smooth_zoom".into(), json!(self.smooth_zoom));
        m.insert("info_panel".into(), json!(self.info_panel));
        m.insert("filmstrip".into(), json!(self.filmstrip));
        m.insert("show_videos".into(), json!(self.show_videos));
        m.insert("shuffle".into(), json!(self.shuffle));
        m.insert("loop".into(), json!(self.loop_show));
        m.insert("ask_lossy".into(), json!(self.ask_lossy));
        m.insert("resident".into(), json!(self.resident));
        m.insert("slideshow_speed".into(), json!(self.slideshow_speed));
        m.insert("targets".into(), json!(self.targets));
        m
    }

    /// Persist a specific set of changed keys atomically, preserving any external edits.
    pub fn save_keys(&self, path: &Path, keys: &[&str]) {
        let mut updates = Map::new();
        for &k in keys {
            match k {
                "transparency" => {
                    updates.insert(k.into(), json!(self.transparency));
                }
                "keep_zoom" => {
                    updates.insert(k.into(), json!(self.keep_zoom));
                }
                "smooth_zoom" => {
                    updates.insert(k.into(), json!(self.smooth_zoom));
                }
                "info_panel" => {
                    updates.insert(k.into(), json!(self.info_panel));
                }
                "filmstrip" => {
                    updates.insert(k.into(), json!(self.filmstrip));
                }
                "show_videos" => {
                    updates.insert(k.into(), json!(self.show_videos));
                }
                "shuffle" => {
                    updates.insert(k.into(), json!(self.shuffle));
                }
                "loop" => {
                    updates.insert(k.into(), json!(self.loop_show));
                }
                "ask_lossy" => {
                    updates.insert(k.into(), json!(self.ask_lossy));
                }
                "resident" => {
                    updates.insert(k.into(), json!(self.resident));
                }
                "slideshow_speed" => {
                    updates.insert(k.into(), json!(self.slideshow_speed));
                }
                "targets" => {
                    updates.insert(k.into(), json!(self.targets));
                }
                "geometry" => {
                    if let Some(g) = self.geometry {
                        updates.insert(k.into(), json!([g[0], g[1], g[2], g[3]]));
                    }
                }
                "maximized" => {
                    updates.insert(k.into(), json!(self.maximized));
                }
                _ => {}
            }
        }
        let _ = config::merge_write(path, &updates, &[], true);
    }

    pub fn set_key(&mut self, key: &str, val: &Value) -> Result<(), String> {
        match key {
            "transparency" => {
                let s = val.as_str().ok_or("expected string")?;
                if !matches!(s, "checker" | "dark" | "light") {
                    return Err("expected checker, dark, or light".into());
                }
                self.transparency = s.to_string();
            }
            "keep_zoom" => self.keep_zoom = val.as_bool().ok_or("expected bool")?,
            "smooth_zoom" => self.smooth_zoom = val.as_bool().ok_or("expected bool")?,
            "info_panel" => self.info_panel = val.as_bool().ok_or("expected bool")?,
            "filmstrip" => self.filmstrip = val.as_bool().ok_or("expected bool")?,
            "show_videos" => self.show_videos = val.as_bool().ok_or("expected bool")?,
            "shuffle" => self.shuffle = val.as_bool().ok_or("expected bool")?,
            "loop" => self.loop_show = val.as_bool().ok_or("expected bool")?,
            "ask_lossy" => self.ask_lossy = val.as_bool().ok_or("expected bool")?,
            "resident" => self.resident = val.as_bool().ok_or("expected bool")?,
            "slideshow_speed" => {
                let v = val.as_i64().ok_or("expected integer")?;
                if !(500..=60000).contains(&v) {
                    return Err("slideshow_speed must be in 500..60000".into());
                }
                self.slideshow_speed = v;
            }
            "targets" => {
                let arr = val.as_array().ok_or("expected JSON list of paths")?;
                if arr.len() > 9 {
                    return Err("at most 9 folders".into());
                }
                let mut out = Vec::new();
                for x in arr {
                    let s = x.as_str().ok_or("expected string path")?;
                    if s.is_empty() || !s.starts_with('/') || s.bytes().any(|b| b < 32) {
                        return Err(format!("not an absolute folder path: {s}"));
                    }
                    if !out.contains(&s.to_string()) {
                        out.push(s.to_string());
                    }
                }
                self.targets = out;
            }
            _ => return Err(format!("unknown key: {key}")),
        }
        Ok(())
    }
}

/// Build the exact `KeyTable` matching `wire.py` (`KEYS`).
pub fn key_table() -> KeyTable {
    let mut keys = KeyTable::new();
    keys.insert(
        "transparency",
        KeySpec::word(
            "checker",
            &["checker", "dark", "light"],
            "background behind transparent pictures",
        ),
    );
    keys.insert(
        "keep_zoom",
        KeySpec::bool(false, "keep the zoom when changing pictures"),
    );
    keys.insert("smooth_zoom", KeySpec::bool(true, "animated zooming"));
    keys.insert("info_panel", KeySpec::bool(false, "side info panel"));
    keys.insert("filmstrip", KeySpec::bool(false, "thumbnail strip"));
    keys.insert(
        "show_videos",
        KeySpec::bool(true, "include video clips in the folder"),
    );
    keys.insert(
        "shuffle",
        KeySpec::bool(false, "slide show in random order"),
    );
    keys.insert("loop", KeySpec::bool(true, "slide show wraps around"));
    keys.insert(
        "ask_lossy",
        KeySpec::bool(true, "warn before a lossy re-save"),
    );
    keys.insert(
        "resident",
        KeySpec::bool(
            true,
            "stay loaded in the background after the last window closes",
        ),
    );
    keys.insert(
        "slideshow_speed",
        KeySpec::int(4000, 500, 60000, "slide show delay in milliseconds"),
    );
    keys.insert(
        "targets",
        KeySpec::Names {
            default: Vec::new(),
            most: 9,
            max_len: 512,
            help: "Move / Copy to: remembered folders, newest first".into(),
        },
    );
    keys
}

// ---------------------------------------------------------------------------
// Formatting helpers matching `nfua_common.fmt` and `ui.py`
// ---------------------------------------------------------------------------

pub fn format_pct(z: f32) -> String {
    let v = z * 100.0;
    if v >= 10.0 {
        format!("{:.0}%", v)
    } else {
        let s = format!("{:.1}%", v);
        s.replace(".0%", "%")
    }
}

pub fn format_int_sep(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

/// Properties "Size" value: the short size plus the exact byte count, without repeating
/// the same number twice for files under 1 KB ("162 bytes", not "162 bytes (162 bytes)").
#[cfg(test)]
pub fn format_size_exact(bytes: u64) -> String {
    if bytes < 1024 {
        format_size(bytes)
    } else {
        format!("{} ({} bytes)", format_size(bytes), format_int_sep(bytes))
    }
}

pub fn format_size_display(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} {}", i18n::tr("Bytes").to_lowercase())
    } else {
        format_size(bytes)
    }
}

pub fn format_size_exact_display(bytes: u64) -> String {
    if bytes < 1024 {
        format_size_display(bytes)
    } else {
        format!(
            "{} ({} {})",
            format_size_display(bytes),
            format_int_sep(bytes),
            i18n::tr("Bytes").to_lowercase()
        )
    }
}

pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} bytes")
    } else if b < 10.0 * KB {
        format!("{:.2} KB", b / KB)
    } else if b < 100.0 * KB {
        format!("{:.1} KB", b / KB)
    } else if b < MB {
        format!("{:.0} KB", b / KB)
    } else if b < 10.0 * MB {
        format!("{:.2} MB", b / MB)
    } else if b < 100.0 * MB {
        format!("{:.1} MB", b / MB)
    } else if b < GB {
        format!("{:.0} MB", b / MB)
    } else {
        format!("{:.2} GB", b / GB)
    }
}

pub fn format_local_datetime(unix_secs: i64) -> String {
    let t = unix_secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    format!(
        "{:02}/{:02}/{:04} {:02}:{:02}",
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_year + 1900,
        tm.tm_hour,
        tm.tm_min
    )
}
