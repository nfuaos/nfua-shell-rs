//! Configuration, CLI key schema, and persistence for NFUA Commander.
//!
//! Primary JSON config: `~/.config/nfua/commander/settings.json`
//! (respects `XDG_CONFIG_HOME`). Falls back to reading legacy `twincmd.conf`
//! strictly read-only if no JSON config exists yet.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::cli::KeySpec;
use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::theme::{self, ThemeMode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::fonts::{is_system_default_font, SYSTEM_DEFAULT_FONT};

pub const APP_NAME: &str = "NFUA Commander";
pub const APP_ID: &str = "nfua-commander";
pub const APP_VERSION: &str = "2.0";

pub const MIN_FONT_PT: u32 = 8;
pub const MAX_FONT_PT: u32 = 24;
pub const DEFAULT_FONT_PT: u32 = 9;

/// Convert typographic points (at 96 logical DPI) to logical pixels (`pt * 4 / 3`).
pub fn pt_to_logical_px(pt: u32) -> f32 {
    ((pt.clamp(MIN_FONT_PT, MAX_FONT_PT) as f32) * (96.0 / 72.0)).clamp(8.0, 32.0)
}

/// Convert typographic points (`8..=24`) to `font_px` (physical px at 200% scale).
pub fn pt_to_px200(pt: u32) -> u32 {
    (pt_to_logical_px(pt) * 2.0).round().clamp(12.0, 64.0) as u32
}

/// Convert `font_px` (physical px at 200% scale) to nearest point size (`8..=24`).
pub fn px200_to_pt(font_px: u32) -> u32 {
    let lpx = (font_px as f32) / 2.0;
    (lpx * (72.0 / 96.0))
        .round()
        .clamp(MIN_FONT_PT as f32, MAX_FONT_PT as f32) as u32
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CommanderSettings {
    pub theme_mode: String, // "follow" | "dark" | "light"
    pub show_hidden: bool,
    pub dir_in_ext: bool,
    pub natural_sort: bool,
    pub browse_archives: bool,
    pub yellow_folders: bool,
    pub folder_icons: String, // "classic" | "esports" | "quick-access" | "explorer"
    pub font_family: String,  // "System default" or any installed system font family
    pub font_size: u32,       // 8..=24 pt (default 9 pt -> 12 logical px -> 24 px at 200%)
    pub font_bold: bool,      // synced with panel_bold
    pub viewer_font_family: String, // "System default" or any installed system font family
    pub viewer_font_size: u32,      // 8..=24 pt (default 9 pt)
    pub panel_bold: bool,
    pub smooth_fonts: Option<bool>,
    pub font_px: u32, // at 200% scale (default 24 -> 12 logical px)
    pub single_instance: bool,
    pub active: String, // "left" | "right"
    pub left_path: String,
    pub right_path: String,
    pub left_cursor: String,
    pub right_cursor: String,
    pub left_sort_col: usize,
    pub left_sort_desc: bool,
    pub right_sort_col: usize,
    pub right_sort_desc: bool,
    pub left_tabs: Vec<String>,
    pub left_tab: usize,
    pub right_tabs: Vec<String>,
    pub right_tab: usize,
    pub left_col_widths: Option<[i32; 3]>,  // [Ext, Size, Date] logical px
    pub right_col_widths: Option<[i32; 3]>, // [Ext, Size, Date] logical px
    pub split_ratio: f32,                   // 0.15..0.85, default 0.5
    pub editor: String,
    pub network_shares: String,
    pub hotlist: Vec<String>,
    pub cmd_history: Vec<String>,
    pub start_menu: Vec<String>,
    pub unpack_subfolder: bool,
}

impl Default for CommanderSettings {
    fn default() -> Self {
        let home = env::var("HOME").unwrap_or_else(|_| "/".to_string());
        Self {
            theme_mode: "follow".to_string(),
            show_hidden: false,
            dir_in_ext: true,
            natural_sort: true,
            browse_archives: true,
            yellow_folders: true,
            folder_icons: "classic".to_string(),
            font_family: SYSTEM_DEFAULT_FONT.to_string(),
            font_size: DEFAULT_FONT_PT,
            font_bold: true,
            viewer_font_family: SYSTEM_DEFAULT_FONT.to_string(),
            viewer_font_size: DEFAULT_FONT_PT,
            panel_bold: true,
            smooth_fonts: None,
            font_px: 24,
            single_instance: true,
            active: "left".to_string(),
            left_path: home,
            right_path: "/".to_string(),
            left_cursor: String::new(),
            right_cursor: String::new(),
            left_sort_col: 0,
            left_sort_desc: false,
            right_sort_col: 0,
            right_sort_desc: false,
            left_tabs: Vec::new(),
            left_tab: 0,
            right_tabs: Vec::new(),
            right_tab: 0,
            left_col_widths: None,
            right_col_widths: None,
            split_ratio: 0.5,
            editor: default_editor(),
            network_shares: String::new(),
            hotlist: Vec::new(),
            cmd_history: Vec::new(),
            start_menu: default_start_menu(),
            unpack_subfolder: true,
        }
    }
}

pub fn default_editor() -> String {
    for cand in ["nfua-notepad", "mousepad", "gedit", "kate", "xdg-open"] {
        if find_in_path(cand).is_some() {
            return cand.to_string();
        }
    }
    "xdg-open".to_string()
}

pub fn default_start_menu() -> Vec<String> {
    let editor = default_editor();
    vec![
        "Terminal=xfce4-terminal".to_string(),
        format!("Text editor={editor}"),
        "Task Manager=nfua-taskmgr --show".to_string(),
        "Explorer here=nfua-explorer %P".to_string(),
    ]
}

pub fn find_in_path(prog: &str) -> Option<PathBuf> {
    if prog.contains('/') {
        let p = PathBuf::from(prog);
        return p.is_file().then_some(p);
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(prog);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub fn config_path() -> PathBuf {
    if let Ok(over) = env::var("NFUA_COMMANDER_CONFIG") {
        if !over.trim().is_empty() {
            return PathBuf::from(over.trim());
        }
    }
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("commander")
        .join("settings.json")
}

fn legacy_ini_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("twincmd")
        .join("twincmd.conf")
}

fn legacy_json_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("twincmd")
        .join("settings.json")
}

fn parse_legacy_cols_px(v: &str) -> Option<[i32; 3]> {
    let nums: Vec<i32> = v
        .split(',')
        .filter_map(|p| p.trim().parse::<i32>().ok())
        .collect();
    if nums.len() == 3 && nums.iter().all(|&n| n >= 36) {
        // Legacy columns_px is stored at 200% device pixels; convert to logical px
        Some([(nums[0] / 2).max(36), (nums[1] / 2).max(36), (nums[2] / 2).max(36)])
    } else {
        None
    }
}

impl CommanderSettings {
    pub fn from_json_str(raw: &str) -> Result<Self, serde_json::Error> {
        let val: Value = serde_json::from_str(raw)?;
        let mut s = Self::from_value_lenient(&val)?;
        if let Some(obj) = val.as_object() {
            let has_font_size = obj.contains_key("font_size");
            let has_font_px = obj.contains_key("font_px");
            if has_font_px && !has_font_size {
                s.font_size = px200_to_pt(s.font_px);
            } else if has_font_size && !has_font_px {
                s.font_px = pt_to_px200(s.font_size);
            }

            let has_font_bold = obj.contains_key("font_bold");
            let has_panel_bold = obj.contains_key("panel_bold");
            if has_panel_bold && !has_font_bold {
                s.font_bold = s.panel_bold;
            } else if has_font_bold && !has_panel_bold {
                s.panel_bold = s.font_bold;
            }
        }
        s.sanitize();
        Ok(s)
    }

    /// Deserialize settings, keeping every valid key even when some keys have the wrong type
    /// (for example a hand-edited `"show_hidden": "yes"`): those fall back to their defaults
    /// instead of throwing the whole file away, which the next save would then overwrite.
    /// A non-object document is still an error.
    fn from_value_lenient(val: &Value) -> Result<Self, serde_json::Error> {
        if let Ok(s) = serde_json::from_value::<Self>(val.clone()) {
            return Ok(s);
        }
        let Some(src) = val.as_object() else {
            return serde_json::from_value::<Self>(val.clone());
        };
        let mut merged = serde_json::Map::new();
        for (k, v) in src {
            merged.insert(k.clone(), v.clone());
            if serde_json::from_value::<Self>(Value::Object(merged.clone())).is_err() {
                merged.remove(k);
            }
        }
        serde_json::from_value(Value::Object(merged))
    }

    pub fn load() -> Self {
        let path = config_path();
        if path.is_file() {
            if let Ok(raw) = fs::read_to_string(&path) {
                if let Ok(s) = Self::from_json_str(&raw) {
                    return s;
                }
            }
        }
        // Read-only fallback from legacy config if present
        let mut s = Self::default();
        s.apply_legacy_readonly();
        s.sanitize();
        s
    }

    fn apply_legacy_readonly(&mut self) {
        let lp = legacy_json_path();
        if let Ok(raw) = fs::read_to_string(&lp) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(fi) = v.get("folder_icons").and_then(|x| x.as_str()) {
                    self.folder_icons = fi.to_string();
                }
            }
        }
        let ini = legacy_ini_path();
        if let Ok(raw) = fs::read_to_string(&ini) {
            let mut section = String::new();
            for line in raw.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                    continue;
                }
                if line.starts_with('[') && line.ends_with(']') {
                    section = line[1..line.len() - 1].trim().to_ascii_lowercase();
                    continue;
                }
                if let Some((k, v)) = line.split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
                    let full_key = if section.is_empty() || section == "general" {
                        k.to_string()
                    } else {
                        format!("{section}/{k}")
                    };
                    match full_key.as_str() {
                        "theme_mode" => self.theme_mode = v.to_string(),
                        "show_hidden" => self.show_hidden = v.eq_ignore_ascii_case("true"),
                        "dir_in_ext" => self.dir_in_ext = v.eq_ignore_ascii_case("true"),
                        "natural_sort" => self.natural_sort = v.eq_ignore_ascii_case("true"),
                        "browse_archives" => self.browse_archives = v.eq_ignore_ascii_case("true"),
                        "folder_color" => self.yellow_folders = v != "blue",
                        "smooth_fonts" => self.smooth_fonts = Some(v.eq_ignore_ascii_case("true")),
                        "panel_font" => {
                            let clean = v.trim_matches('"');
                            let parts: Vec<&str> = clean.split(',').collect();
                            if let Some(fam) = parts.first().map(|s| s.trim()).filter(|s| !s.is_empty()) {
                                if !is_system_default_font(fam) {
                                    self.font_family = fam.to_string();
                                }
                            }
                            if let Some(w_str) = parts.get(4) {
                                if let Ok(w) = w_str.trim().parse::<i32>() {
                                    // Legacy weight (50=Normal, 63=DemiBold, 75=Bold) or CSS weight (400=Regular, 600=Semibold, 700=Bold)
                                    self.panel_bold = if w > 100 { w >= 550 } else { w >= 60 };
                                }
                            } else {
                                let low = clean.to_ascii_lowercase();
                                self.panel_bold = low.contains("bold") || low.contains("semibold") || low.contains("demibold");
                            }
                            self.font_bold = self.panel_bold;
                        }
                        "font_px" => {
                            if let Ok(px) = v.parse::<u32>() {
                                self.font_px = px;
                                self.font_size = px200_to_pt(px);
                            }
                        }
                        "single_instance" => {
                            self.single_instance = v.eq_ignore_ascii_case("true")
                        }
                        "active" => self.active = v.to_string(),
                        "left/path" if !v.is_empty() => self.left_path = v.to_string(),
                        "right/path" if !v.is_empty() => self.right_path = v.to_string(),
                        "left/sort_col" => {
                            if let Ok(c) = v.parse::<usize>() {
                                self.left_sort_col = c.min(3);
                            }
                        }
                        "right/sort_col" => {
                            if let Ok(c) = v.parse::<usize>() {
                                self.right_sort_col = c.min(3);
                            }
                        }
                        "left/sort_desc" => self.left_sort_desc = v.eq_ignore_ascii_case("true"),
                        "right/sort_desc" => self.right_sort_desc = v.eq_ignore_ascii_case("true"),
                        "left/columns_px" => {
                            if let Some(cols) = parse_legacy_cols_px(v) {
                                self.left_col_widths = Some(cols);
                            }
                        }
                        "right/columns_px" => {
                            if let Some(cols) = parse_legacy_cols_px(v) {
                                self.right_col_widths = Some(cols);
                            }
                        }
                        "editor" if !v.is_empty() => self.editor = v.to_string(),
                        "network_shares" => self.network_shares = v.to_string(),
                        _ => {}
                    }
                }
            }
        }
    }

    pub fn sanitize(&mut self) {
        if !matches!(self.theme_mode.as_str(), "follow" | "dark" | "light") {
            self.theme_mode = "follow".to_string();
        }
        if !matches!(
            self.folder_icons.as_str(),
            "classic" | "esports" | "quick-access" | "explorer"
        ) {
            self.folder_icons = "classic".to_string();
        }
        if self.active != "left" && self.active != "right" {
            self.active = "left".to_string();
        }
        self.left_sort_col = self.left_sort_col.min(3);
        self.right_sort_col = self.right_sort_col.min(3);
        self.split_ratio = self.split_ratio.clamp(0.15, 0.85);
        if self.font_px == 0 {
            self.font_px = 24;
        } else {
            self.font_px = self.font_px.clamp(12, 64);
        }
        if self.font_size == 0 {
            self.font_size = px200_to_pt(self.font_px);
        } else {
            self.font_size = self.font_size.clamp(MIN_FONT_PT, MAX_FONT_PT);
        }
        if is_system_default_font(&self.font_family) {
            self.font_family = SYSTEM_DEFAULT_FONT.to_string();
        } else {
            self.font_family = self.font_family.trim().to_string();
        }
        if is_system_default_font(&self.viewer_font_family) {
            self.viewer_font_family = SYSTEM_DEFAULT_FONT.to_string();
        } else {
            self.viewer_font_family = self.viewer_font_family.trim().to_string();
        }
        if self.viewer_font_size == 0 {
            self.viewer_font_size = DEFAULT_FONT_PT;
        } else {
            self.viewer_font_size = self.viewer_font_size.clamp(MIN_FONT_PT, MAX_FONT_PT);
        }
        if self.editor.trim().is_empty() {
            self.editor = default_editor();
        }
        if self.start_menu.is_empty() {
            self.start_menu = default_start_menu();
        }
        // Hand-edited / corrupt column widths: same bounds as dragging a header divider.
        for widths in [&mut self.left_col_widths, &mut self.right_col_widths] {
            if let Some(w) = widths.as_mut() {
                for v in w.iter_mut() {
                    *v = (*v).clamp(36, 400);
                }
            }
        }
        if self.cmd_history.len() > 50 {
            self.cmd_history.truncate(50);
        }
    }

    pub fn save(&self) -> Result<(), String> {
        let path = config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        let val = serde_json::to_value(self).map_err(|e| e.to_string())?;
        let obj = val
            .as_object()
            .ok_or_else(|| "settings must serialize to a JSON object".to_string())?;
        config::atomic_write_json(&path, obj).map_err(|e| e.to_string())
    }

    pub fn is_light(&self, cli_override: Option<&str>) -> bool {
        let setting = cli_override.unwrap_or(&self.theme_mode);
        match setting {
            "light" => true,
            "dark" => false,
            _ => theme::current_theme().apps_mode == ThemeMode::Light,
        }
    }

    pub fn resolved_theme_name(&self, cli_override: Option<&str>) -> &'static str {
        if self.is_light(cli_override) {
            "light"
        } else {
            "dark"
        }
    }

    pub fn effective_folder_set(&self) -> String {
        if self.folder_icons != "explorer" {
            return self.folder_icons.clone();
        }
        let exp_cfg = paths::xdg_base(XdgKind::Config)
            .join("nfua")
            .join("explorer")
            .join("config.json");
        if let Ok(raw) = fs::read_to_string(&exp_cfg) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(s) = v.get("folder_icons").and_then(|x| x.as_str()) {
                    if matches!(s, "classic" | "esports" | "quick-access") {
                        return s.to_string();
                    }
                }
            }
        }
        "classic".to_string()
    }

    pub fn logical_font_px(&self) -> f32 {
        (self.font_px as f32 / 2.0).clamp(8.0, 32.0)
    }

    pub fn viewer_logical_font_px(&self) -> f32 {
        pt_to_logical_px(self.viewer_font_size)
    }

    pub fn effective_font_family(&self) -> Option<&str> {
        let t = self.font_family.trim();
        (!is_system_default_font(t)).then_some(t)
    }

    pub fn effective_viewer_font_family(&self) -> Option<&str> {
        let t = self.viewer_font_family.trim();
        (!is_system_default_font(t)).then_some(t)
    }

    pub fn set_font_size_pt(&mut self, pt: u32) {
        let clamped = pt.clamp(MIN_FONT_PT, MAX_FONT_PT);
        self.font_size = clamped;
        self.font_px = pt_to_px200(clamped);
    }

    pub fn set_font_bold(&mut self, bold: bool) {
        self.font_bold = bold;
        self.panel_bold = bold;
    }

    pub fn get_key(&self, key: &str) -> Option<Value> {
        match key {
            "theme_mode" => Some(json!(self.theme_mode)),
            "show_hidden" => Some(json!(self.show_hidden)),
            "dir_in_ext" => Some(json!(self.dir_in_ext)),
            "natural_sort" => Some(json!(self.natural_sort)),
            "browse_archives" => Some(json!(self.browse_archives)),
            "yellow_folders" => Some(json!(self.yellow_folders)),
            "folder_icons" => Some(json!(self.folder_icons)),
            "font_family" => Some(json!(self.font_family)),
            "font_size" => Some(json!(self.font_size)),
            "font_bold" => Some(json!(self.font_bold)),
            "viewer_font_family" => Some(json!(self.viewer_font_family)),
            "viewer_font_size" => Some(json!(self.viewer_font_size)),
            "panel_bold" => Some(json!(self.panel_bold)),
            "font_px" => Some(json!(self.font_px)),
            "single_instance" => Some(json!(self.single_instance)),
            "active" => Some(json!(self.active)),
            "left_path" => Some(json!(self.left_path)),
            "right_path" => Some(json!(self.right_path)),
            "editor" => Some(json!(self.editor)),
            "unpack_subfolder" => Some(json!(self.unpack_subfolder)),
            _ => None,
        }
    }

    pub fn set_key(&mut self, key: &str, raw: &str) -> Result<Value, String> {
        let parse_bool = |s: &str| -> Result<bool, String> {
            match s.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => Ok(true),
                "0" | "false" | "no" | "off" => Ok(false),
                _ => Err(format!("invalid bool value {s:?} for {key}")),
            }
        };
        match key {
            "theme_mode" => {
                let v = raw.trim().to_ascii_lowercase();
                if !matches!(v.as_str(), "follow" | "dark" | "light") {
                    return Err("theme_mode must be follow, dark, or light".into());
                }
                self.theme_mode = v;
            }
            "show_hidden" => self.show_hidden = parse_bool(raw)?,
            "dir_in_ext" => self.dir_in_ext = parse_bool(raw)?,
            "natural_sort" => self.natural_sort = parse_bool(raw)?,
            "browse_archives" => self.browse_archives = parse_bool(raw)?,
            "yellow_folders" => self.yellow_folders = parse_bool(raw)?,
            "folder_icons" => {
                let v = raw.trim().to_ascii_lowercase();
                if !matches!(v.as_str(), "classic" | "esports" | "quick-access" | "explorer") {
                    return Err(
                        "folder_icons must be classic, esports, quick-access, or explorer".into(),
                    );
                }
                self.folder_icons = v;
            }
            "font_family" => {
                if is_system_default_font(raw) {
                    self.font_family = SYSTEM_DEFAULT_FONT.to_string();
                } else {
                    self.font_family = raw.trim().to_string();
                }
            }
            "font_size" => {
                let v: u32 = raw.trim().parse().map_err(|_| "font_size must be an integer")?;
                if !(MIN_FONT_PT..=MAX_FONT_PT).contains(&v) {
                    return Err(format!(
                        "font_size must be between {MIN_FONT_PT} and {MAX_FONT_PT}"
                    ));
                }
                self.set_font_size_pt(v);
            }
            "font_bold" | "panel_bold" => {
                let b = parse_bool(raw)?;
                self.set_font_bold(b);
            }
            "viewer_font_family" => {
                if is_system_default_font(raw) {
                    self.viewer_font_family = SYSTEM_DEFAULT_FONT.to_string();
                } else {
                    self.viewer_font_family = raw.trim().to_string();
                }
            }
            "viewer_font_size" => {
                let v: u32 = raw
                    .trim()
                    .parse()
                    .map_err(|_| "viewer_font_size must be an integer")?;
                if !(MIN_FONT_PT..=MAX_FONT_PT).contains(&v) {
                    return Err(format!(
                        "viewer_font_size must be between {MIN_FONT_PT} and {MAX_FONT_PT}"
                    ));
                }
                self.viewer_font_size = v;
            }
            "font_px" => {
                let v: u32 = raw.trim().parse().map_err(|_| "font_px must be an integer")?;
                if !(12..=64).contains(&v) {
                    return Err("font_px must be between 12 and 64".into());
                }
                self.font_px = v;
                self.font_size = px200_to_pt(v);
            }
            "single_instance" => self.single_instance = parse_bool(raw)?,
            "active" => {
                let v = raw.trim().to_ascii_lowercase();
                if v != "left" && v != "right" {
                    return Err("active must be left or right".into());
                }
                self.active = v;
            }
            "left_path" => {
                if !Path::new(raw.trim()).is_absolute() {
                    return Err("left_path must be an absolute path".into());
                }
                self.left_path = raw.trim().to_string();
            }
            "right_path" => {
                if !Path::new(raw.trim()).is_absolute() {
                    return Err("right_path must be an absolute path".into());
                }
                self.right_path = raw.trim().to_string();
            }
            "editor" => {
                let v = raw.trim();
                if v.is_empty() {
                    return Err("editor cannot be empty".into());
                }
                self.editor = v.to_string();
            }
            "unpack_subfolder" => self.unpack_subfolder = parse_bool(raw)?,
            _ => return Err(format!("unknown key {key:?}")),
        }
        self.sanitize();
        Ok(self.get_key(key).unwrap_or(Value::Null))
    }
}

pub fn key_specs() -> BTreeMap<String, KeySpec> {
    let mut m = BTreeMap::new();
    m.insert(
        "theme_mode".into(),
        KeySpec::word("follow", &["follow", "dark", "light"], "Color scheme mode"),
    );
    m.insert(
        "show_hidden".into(),
        KeySpec::bool(false, "Show hidden dot-files and system entries"),
    );
    m.insert(
        "dir_in_ext".into(),
        KeySpec::bool(true, "Display <DIR> tag in Ext column"),
    );
    m.insert(
        "natural_sort".into(),
        KeySpec::bool(true, "Natural numeric sorting (file2 before file10)"),
    );
    m.insert(
        "browse_archives".into(),
        KeySpec::bool(true, "Enter opens archives like folders"),
    );
    m.insert(
        "yellow_folders".into(),
        KeySpec::bool(true, "Use classic yellow folder icons"),
    );
    m.insert(
        "folder_icons".into(),
        KeySpec::word(
            "classic",
            &["classic", "esports", "quick-access", "explorer"],
            "Folder icon set",
        ),
    );
    m.insert(
        "font_family".into(),
        KeySpec::text(
            SYSTEM_DEFAULT_FONT,
            256,
            true,
            "Custom panel font family name (or \"System default\")",
        ),
    );
    m.insert(
        "font_size".into(),
        KeySpec::int(
            DEFAULT_FONT_PT as i64,
            MIN_FONT_PT as i64,
            MAX_FONT_PT as i64,
            "Panel font size in points (8..24)",
        ),
    );
    m.insert(
        "font_bold".into(),
        KeySpec::bool(true, "Use bold font weight in file panels"),
    );
    m.insert(
        "viewer_font_family".into(),
        KeySpec::text(
            SYSTEM_DEFAULT_FONT,
            256,
            true,
            "Custom F3 viewer font family name (or \"System default\")",
        ),
    );
    m.insert(
        "viewer_font_size".into(),
        KeySpec::int(
            DEFAULT_FONT_PT as i64,
            MIN_FONT_PT as i64,
            MAX_FONT_PT as i64,
            "F3 viewer font size in points (8..24)",
        ),
    );
    m.insert(
        "panel_bold".into(),
        KeySpec::bool(true, "Use bold font weight in file panels and column headers"),
    );
    m.insert(
        "font_px".into(),
        KeySpec::int(24, 12, 64, "Panel text height in pixels at 200% scale"),
    );
    m.insert(
        "single_instance".into(),
        KeySpec::bool(true, "Keep a single Commander window"),
    );
    m.insert(
        "active".into(),
        KeySpec::word("left", &["left", "right"], "Active panel side"),
    );
    m.insert(
        "left_path".into(),
        KeySpec::text("/", 4096, false, "Left panel initial directory"),
    );
    m.insert(
        "right_path".into(),
        KeySpec::text("/", 4096, false, "Right panel initial directory"),
    );
    m.insert(
        "editor".into(),
        KeySpec::text("nfua-notepad", 512, false, "Editor command for F4"),
    );
    m.insert(
        "unpack_subfolder".into(),
        KeySpec::bool(true, "Unpack multi-item archives into subfolder"),
    );
    m
}
