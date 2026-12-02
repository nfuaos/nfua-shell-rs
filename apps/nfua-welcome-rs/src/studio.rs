//! Step 2: Look & Style (NFUA Studio presets, Start menu layout, folder/icon style,
//! window corners, and bundled 4K wallpapers).
//!
//! Mirrors `nfua_welcome/studio.py`.

use crate::safety::{self, Refused, CFG_APP};
use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::theme::{self, UiStyle};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

pub const NAME: &str = "Welcome look";
pub const DEFAULT_WALLPAPER_ID: &str = "nfua-crimson-chevron-4k";

pub const ACCENTS: &[&str] = &[
    "#0078d7", "#0063b1", "#8764b8", "#b146c2", "#e3008c", "#c30052", "#e81123", "#ca5010",
    "#ff8c00", "#986f0b", "#10893e", "#00b294", "#038387", "#2d7d9a", "#515c6b", "#69797e",
];

#[derive(Debug, Clone, Copy)]
pub struct UiStyleSpec {
    pub id: &'static str,
    pub title: &'static str,
    pub desc: &'static str,
}

pub const UI_STYLES: &[UiStyleSpec] = &[
    UiStyleSpec {
        id: "classic",
        title: "Classic",
        desc: "Sharp traditional taskbar, classic flyouts, Search & menus",
    },
    UiStyleSpec {
        id: "modern",
        title: "Modern (Titanium Neon)",
        desc: "Plush rounded floating Search, Action Center, Flyouts, Context Menus & high-contrast armor cards",
    },
];

#[derive(Debug, Clone, Copy)]
pub struct LiveWallpaperSpec {
    pub id: &'static str,
    pub title: &'static str,
    pub subtitle: &'static str,
}

pub const LIVE_WALLPAPERS: &[LiveWallpaperSpec] = &[
    LiveWallpaperSpec {
        id: "off",
        title: "Off",
        subtitle: "Static 4K wallpaper",
    },
    LiveWallpaperSpec {
        id: "aurora-silk",
        title: "Aurora Silk",
        subtitle: "Ambient flowing neon waves",
    },
    LiveWallpaperSpec {
        id: "starfield",
        title: "Starfield",
        subtitle: "Deep-space drifting stars",
    },
];

#[derive(Debug, Clone, Copy)]
pub struct StyleSpec {
    pub id: &'static str,
    pub title: &'static str,
    pub subtitle: &'static str,
    pub desc: &'static str,
    pub startmenu_layout: &'static str,
}

pub const STYLES: &[StyleSpec] = &[
    StyleSpec {
        id: "classic",
        title: "Classic Desktop",
        subtitle: "Classic bar \u{00b7} Classic 2-column Start menu",
        desc: "Classic left taskbar and Classic 2-column Start menu with familiar desktop shortcuts (mix & match anytime in Settings \u{2192} Personalisation \u{2192} Start)",
        startmenu_layout: "classic",
    },
    StyleSpec {
        id: "modern",
        title: "Modern Centered",
        subtitle: "Centered bar \u{00b7} Modern Grid Start menu",
        desc: "Centered taskbar and Modern Grid Start menu with familiar desktop shortcuts (mix & match anytime in Settings \u{2192} Personalisation \u{2192} Start)",
        startmenu_layout: "modern",
    },
];

#[derive(Debug, Clone, Copy)]
pub struct FolderStyleSpec {
    pub id: &'static str,
    pub title: &'static str,
    pub icon_style: &'static str,
}

pub const FOLDER_STYLES: &[FolderStyleSpec] = &[
    FolderStyleSpec {
        id: "classic",
        title: "Classic / Rounded",
        icon_style: "line",
    },
    FolderStyleSpec {
        id: "esports",
        title: "Esports",
        icon_style: "sharp",
    },
];

#[derive(Debug, Clone, Copy)]
pub struct CornerRadiusSpec {
    pub value: i32,
    pub title: &'static str,
}

pub const CORNER_RADII: &[CornerRadiusSpec] = &[
    CornerRadiusSpec { value: 0, title: "Square (Off)" },
    CornerRadiusSpec { value: 4, title: "Small" },
    CornerRadiusSpec { value: 8, title: "Medium" },
    CornerRadiusSpec { value: 12, title: "Large" },
];

pub const BUNDLED_WALLPAPERS: &[(&str, &str, &str)] = &[
    ("nfua-crimson-chevron-4k", "Crimson Chevron", "Ruby geometric"),
    ("nfua-midnight-silk-4k", "Midnight Silk", "Deep indigo waves"),
    ("nfua-ember-ridge-4k", "Ember Ridge", "Warm obsidian glow"),
    ("nfua-emerald-blade-4k", "Emerald Blade", "Crisp dark teal"),
    ("nfua-amethyst-eclipse-4k", "Amethyst Eclipse", "Violet horizon"),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WallpaperInfo {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LookState {
    pub available: bool,
    pub presets: Vec<String>,
    pub mode: String,
    pub accent: String,
    pub accent_surfaces: bool,
    pub ui_style: String,
    pub style: String,
    pub startmenu_layout_available: bool,
    pub startmenu_layout: String,
    pub folder_icons_available: bool,
    pub folder_icons: String,
    pub icon_style_available: bool,
    pub icon_style: String,
    pub corner_radius_available: bool,
    pub corner_radius: i32,
    pub live_wallpaper: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LookChoice {
    pub preset: String,
    pub mode: Option<String>,
    pub accent: Option<String>,
    pub accent_surfaces: Option<bool>,
    pub ui_style: Option<String>,
    pub style: Option<String>,
    pub wallpaper: Option<String>,
    pub live_wallpaper: Option<String>,
    pub folder_icons: Option<String>,
    pub corner_radius: Option<i32>,
}

pub fn desktop_config_path() -> PathBuf {
    paths::config_dir("desktop")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua/desktop"))
        .join("config.json")
}

pub fn current_ui_style() -> UiStyle {
    theme::ui_style()
}

/// Atomically merge `"ui_style"` into a `theme.json` path (fence-checked; preserves sibling keys).
pub fn merge_ui_style_file(path: &Path, style: UiStyle) -> Result<(), Refused> {
    safety::check_write(path)?;
    let mut obj = Map::new();
    obj.insert("ui_style".into(), json!(style.as_str()));
    config::merge_write(path, &obj, &[], true).map_err(Refused)?;
    Ok(())
}

/// Gated 1-click writer for global shell UI design (`~/.config/nfua/shell/theme.json`).
pub fn write_ui_style(style: UiStyle) -> Result<(), Refused> {
    safety::require()?;
    merge_ui_style_file(&theme::theme_file(), style)?;
    if let Some(cmd) = safety::app_command("nfua-frames") {
        let argv = vec![
            cmd.to_string_lossy().into_owned(),
            "--sync-accent".to_string(),
        ];
        let _ = safety::spawn_detached(&argv);
    }
    Ok(())
}

pub fn read_live_wallpaper_from(path: &Path) -> String {
    let map = config::read(path);
    let raw = config::get_in(&map, "wallpaper.live")
        .and_then(Value::as_str)
        .unwrap_or("off")
        .trim()
        .to_ascii_lowercase();
    if LIVE_WALLPAPERS.iter().any(|lw| lw.id == raw) {
        raw
    } else {
        "off".to_string()
    }
}

pub fn current_live_wallpaper() -> String {
    read_live_wallpaper_from(&desktop_config_path())
}

/// Atomically merge `"wallpaper.live"` into a desktop `config.json` path (fence-checked; preserves sibling keys).
pub fn merge_live_wallpaper_file(path: &Path, live_id: &str) -> Result<(), Refused> {
    let low = live_id.trim().to_ascii_lowercase();
    if !LIVE_WALLPAPERS.iter().any(|lw| lw.id == low) {
        return Err(Refused(
            "live_wallpaper must be one of: off, aurora-silk, starfield".to_string(),
        ));
    }
    safety::check_write(path)?;
    let mut obj = Map::new();
    obj.insert("wallpaper.live".into(), json!(low));
    config::merge_write(path, &obj, &[], true).map_err(Refused)?;
    Ok(())
}

/// Gated writer for Live Wallpaper (`~/.config/nfua/desktop/config.json` -> `wallpaper.live`).
pub fn write_live_wallpaper(live_id: &str) -> Result<(), Refused> {
    safety::require()?;
    merge_live_wallpaper_file(&desktop_config_path(), live_id)
}

pub fn startmenu_layout_for_style(style_id: &str) -> Option<&'static str> {
    STYLES
        .iter()
        .find(|s| s.id == style_id)
        .map(|s| s.startmenu_layout)
}

pub fn icon_style_for_folder_style(folder_style: &str) -> Option<&'static str> {
    FOLDER_STYLES
        .iter()
        .find(|f| f.id == folder_style)
        .map(|f| f.icon_style)
}

pub fn wallpaper_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(env_dir) = safety::test_env("NFUA_WELCOME_BACKGROUNDS") {
        dirs.push(PathBuf::from(env_dir));
    }
    dirs.push(PathBuf::from("/usr/share/backgrounds/nfua"));
    // Check sibling nfua-backgrounds artwork folder if present in a local source checkout
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors().take(6) {
            let cand = anc.join("nfua-backgrounds/artwork");
            if cand.is_dir() {
                dirs.push(cand);
                break;
            }
        }
    }
    if let Ok(xdg_data) = std::env::var("XDG_DATA_HOME") {
        let cand = PathBuf::from(xdg_data).join("backgrounds/nfua");
        if cand.is_dir() {
            dirs.push(cand);
        }
    }
    dirs.into_iter().filter(|d| d.is_dir()).collect()
}

pub fn wallpapers() -> Vec<WallpaperInfo> {
    let dirs = wallpaper_dirs();
    let mut out = Vec::new();
    for &(wid, title, sub) in BUNDLED_WALLPAPERS {
        let mut found = None;
        for d in &dirs {
            for ext in [".png", ".jpg", ".jpeg"] {
                let cand = d.join(format!("{wid}{ext}"));
                if cand.is_file() {
                    found = Some(cand);
                    break;
                }
            }
            if found.is_some() {
                break;
            }
        }
        if let Some(p) = found {
            out.push(WallpaperInfo {
                id: wid.to_string(),
                title: title.to_string(),
                subtitle: sub.to_string(),
                path: p.to_string_lossy().into_owned(),
            });
        }
    }
    out
}

pub fn default_wallpaper_path() -> Option<String> {
    let ws = wallpapers();
    ws.iter()
        .find(|w| w.id == DEFAULT_WALLPAPER_ID)
        .or_else(|| ws.first())
        .map(|w| w.path.clone())
}

pub fn resolve_wallpaper(val: &str) -> Option<String> {
    let s = val.trim();
    if s.is_empty() {
        return None;
    }
    let expanded = if let Some(rest) = s.strip_prefix("~/") {
        paths::home_dir().join(rest)
    } else {
        PathBuf::from(s)
    };
    if expanded.is_file() {
        return Some(expanded.to_string_lossy().into_owned());
    }
    wallpapers()
        .into_iter()
        .find(|w| w.id == s)
        .map(|w| w.path)
}

fn is_hex_color(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 7 && b[0] == b'#' && b[1..].iter().all(|c| c.is_ascii_hexdigit())
}

pub fn normal(choice: &LookChoice) -> Result<LookChoice, String> {
    let mut c = choice.clone();
    if let Some(ref m) = c.mode {
        if m != "light" && m != "dark" {
            return Err("mode must be light or dark".to_string());
        }
    }
    if let Some(ref a) = c.accent {
        if !is_hex_color(a) {
            return Err("accent must be #rrggbb".to_string());
        }
        c.accent = Some(a.to_ascii_lowercase());
    }
    if let Some(ref us) = c.ui_style {
        let parsed = UiStyle::from_str_opt(us)
            .ok_or_else(|| "ui_style must be one of: classic, modern".to_string())?;
        c.ui_style = Some(parsed.as_str().to_string());
    }
    if let Some(ref s) = c.style {
        let low = s.trim().to_ascii_lowercase();
        if !STYLES.iter().any(|st| st.id == low) {
            return Err("style must be one of: classic, modern".to_string());
        }
        c.style = Some(low);
    }
    if let Some(ref wp) = c.wallpaper {
        let resolved = resolve_wallpaper(wp)
            .ok_or_else(|| format!("wallpaper not found: {wp:?}"))?;
        c.wallpaper = Some(resolved);
    }
    if let Some(ref lw) = c.live_wallpaper {
        let low = lw.trim().to_ascii_lowercase();
        if !LIVE_WALLPAPERS.iter().any(|item| item.id == low) {
            return Err("live_wallpaper must be one of: off, aurora-silk, starfield".to_string());
        }
        c.live_wallpaper = Some(low);
    }
    if let Some(ref fi) = c.folder_icons {
        let low = fi.trim().to_ascii_lowercase();
        if !FOLDER_STYLES.iter().any(|f| f.id == low) {
            return Err("folder_icons must be one of: classic, esports".to_string());
        }
        c.folder_icons = Some(low);
    }
    if let Some(cr) = c.corner_radius {
        if !CORNER_RADII.iter().any(|r| r.value == cr) {
            return Err("corner_radius must be one of: 0, 4, 8, 12".to_string());
        }
    }
    Ok(c)
}

pub fn has_studio_parts(c: &LookChoice) -> bool {
    !c.preset.is_empty()
        || c.mode.is_some()
        || c.accent.is_some()
        || c.accent_surfaces.is_some()
        || c.style.is_some()
        || c.wallpaper.is_some()
}

pub fn is_empty(c: &LookChoice) -> bool {
    !has_studio_parts(c)
        && c.ui_style.is_none()
        && c.live_wallpaper.is_none()
        && c.folder_icons.is_none()
        && c.corner_radius.is_none()
}

fn run_json(argv: &[&str]) -> Result<Value, String> {
    let r = safety::run(argv, 60, true).map_err(|e| e.0)?;
    if r.code != 0 {
        let msg = if !r.stderr.trim().is_empty() {
            r.stderr.trim().to_string()
        } else if !r.stdout.trim().is_empty() {
            r.stdout.trim().to_string()
        } else {
            format!("exit {}", r.code)
        };
        return Err(msg[..msg.len().min(300)].to_string());
    }
    serde_json::from_str::<Value>(&r.stdout)
        .map_err(|_| "NFUA Studio gave no readable answer".to_string())
}

fn query_string_key(app: &str, key: &str, allowed: &[&str], default_val: &str) -> (bool, String) {
    let Some(cmd) = safety::app_command(app) else {
        return (false, default_val.to_string());
    };
    let cs = cmd.to_string_lossy().into_owned();
    if let Ok(r) = safety::run(&[&cs, "--get", key], 20, true) {
        if r.code == 0 {
            let parsed = serde_json::from_str::<Value>(&r.stdout)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| r.stdout.trim().trim_matches('"').trim_matches('\'').to_string());
            let low = parsed.trim().to_ascii_lowercase();
            if allowed.contains(&low.as_str()) {
                return (true, low);
            }
        }
    }
    (true, default_val.to_string())
}

pub fn current_startmenu_layout() -> (bool, String) {
    query_string_key("nfua-startmenu", "layout", &["classic", "modern"], "classic")
}

pub fn current_folder_icons() -> (bool, String) {
    query_string_key(
        "nfua-explorer",
        "folder_icons",
        &["classic", "esports"],
        "classic",
    )
}

pub fn current_icon_style() -> (bool, String) {
    query_string_key("nfua-settings", "icon_style", &["line", "sharp"], "line")
}

pub fn current_corner_radius() -> (bool, i32) {
    let Some(cmd) = safety::app_command("nfua-frames") else {
        return (false, 0);
    };
    let cs = cmd.to_string_lossy().into_owned();
    if let Ok(r) = safety::run(&[&cs, "--get", "corner_radius"], 20, true) {
        if r.code == 0 {
            if let Ok(v) = r.stdout.trim().parse::<i32>() {
                if (0..=12).contains(&v) {
                    return (true, v);
                }
            }
        }
    }
    (true, 0)
}

pub fn now() -> LookState {
    let cmd = safety::app_command("nfua-studio");
    let (sm_avail, sm_val) = current_startmenu_layout();
    let (fi_avail, fi_val) = current_folder_icons();
    let (is_avail, is_val) = current_icon_style();
    let (cr_avail, cr_val) = current_corner_radius();
    let cur_ui_style = current_ui_style().as_str().to_string();
    let cur_live_wp = current_live_wallpaper();
    let mut d = LookState {
        available: cmd.is_some(),
        presets: Vec::new(),
        mode: String::new(),
        accent: String::new(),
        accent_surfaces: false,
        ui_style: cur_ui_style,
        style: if sm_avail {
            sm_val.clone()
        } else {
            "classic".to_string()
        },
        startmenu_layout_available: sm_avail,
        startmenu_layout: sm_val,
        folder_icons_available: fi_avail,
        folder_icons: fi_val,
        icon_style_available: is_avail,
        icon_style: is_val,
        corner_radius_available: cr_avail,
        corner_radius: cr_val,
        live_wallpaper: cur_live_wp,
        error: None,
    };
    let Some(cmd) = cmd else {
        d.error = Some("NFUA Studio is not installed.".to_string());
        return d;
    };
    let cs = cmd.to_string_lossy().into_owned();
    match run_json(&[&cs, "--presets", "--json"]) {
        Ok(pv) => {
            if let Some(arr) = pv.get("presets").and_then(|v| v.as_array()) {
                d.presets = arr
                    .iter()
                    .filter_map(|p| p.get("name").and_then(|n| n.as_str()).map(str::to_string))
                    .collect();
            }
        }
        Err(e) => {
            d.error = Some(e);
            return d;
        }
    }
    match run_json(&[&cs, "--snapshot", "--json"]) {
        Ok(snap) => {
            let parts = snap.get("parts").unwrap_or(&snap);
            d.mode = parts
                .get("mode")
                .and_then(|m| m.get("apps"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let fr = parts.get("frames");
            let tb = parts.get("taskbar");
            d.accent = fr
                .and_then(|f| f.get("accent_color"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            d.accent_surfaces = fr
                .and_then(|f| f.get("accent_border"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || tb
                    .and_then(|t| t.get("accent"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            let tb_style = tb
                .and_then(|t| t.get("style"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let tb_align = tb
                .and_then(|t| t.get("alignment"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if STYLES.iter().any(|s| s.id == tb_style) {
                d.style = tb_style;
            } else if tb_align == "center" {
                d.style = "modern".to_string();
            } else {
                d.style = "classic".to_string();
            }
        }
        Err(e) => {
            d.error = Some(e);
        }
    }
    d
}

fn overlay_parts(mut parts: Map<String, Value>, c: &LookChoice) -> Value {
    if let Some(ref m) = c.mode {
        parts.insert("mode".into(), json!({ "apps": m, "shell": m }));
    }
    if let Some(ref style) = c.style {
        let mut tb = parts
            .get("taskbar")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        if style == "modern" {
            tb.insert("style".into(), json!("modern"));
            tb.insert("alignment".into(), json!("center"));
        } else {
            tb.insert("style".into(), json!("classic"));
            tb.insert("alignment".into(), json!("left"));
        }
        parts.insert("taskbar".into(), Value::Object(tb));
        let mut fr = parts
            .get("frames")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        fr.insert("button_layout".into(), json!("O|HMC"));
        fr.insert("title_alignment".into(), json!("left"));
        parts.insert("frames".into(), Value::Object(fr));
    }
    if c.accent.is_some() || c.accent_surfaces.is_some() {
        let mut fr = parts
            .get("frames")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        if let Some(ref a) = c.accent {
            fr.insert("accent_color".into(), json!(a));
        }
        if let Some(surf) = c.accent_surfaces {
            fr.insert("accent_border".into(), json!(surf));
            let mut tb = parts
                .get("taskbar")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            tb.insert("accent".into(), json!(surf));
            parts.insert("taskbar".into(), Value::Object(tb));
        }
        parts.insert("frames".into(), Value::Object(fr));
    }
    if let Some(ref wp) = c.wallpaper {
        parts.insert(
            "wallpaper".into(),
            json!({ "mode": "picture", "image": wp, "style": "fill" }),
        );
    }
    Value::Object(parts)
}

pub fn build_preset(choice: &LookChoice, folder: &Path) -> Result<Option<PathBuf>, String> {
    let c = normal(choice)?;
    if !has_studio_parts(&c) {
        return Ok(None);
    }
    let _cmd = safety::app_command("nfua-studio")
        .ok_or_else(|| "NFUA Studio is not installed.".to_string())?;
    fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    let dest = folder.join("welcome-look.json");
    safety::check_write(&dest).map_err(|e| e.0)?;
    let theme = json!({
        "format": 1,
        "kind": "nfua-theme",
        "name": if c.preset.is_empty() { NAME.to_string() } else { format!("{NAME} ({})", c.preset) },
        "author": "",
        "parts": overlay_parts(Map::new(), &c),
    });
    let text = serde_json::to_string_pretty(&theme).map_err(|e| e.to_string())?;
    fs::write(&dest, text).map_err(|e| e.to_string())?;
    Ok(Some(dest))
}

fn state_folder() -> PathBuf {
    paths::app_dir(XdgKind::State, CFG_APP)
        .unwrap_or_else(|_| paths::home_dir().join(".local/state/nfua/welcome"))
        .join("look")
}

pub fn plan(choice: &LookChoice) -> Result<Value, String> {
    let c = normal(choice)?;
    if is_empty(&c) {
        return Ok(json!({ "nothing": true, "changes": {}, "notes": [], "choice": c }));
    }
    let mut changes = Map::new();
    let mut skipped = Map::new();
    let mut notes: Vec<String> = Vec::new();
    let mut err: Option<String> = None;

    if has_studio_parts(&c) {
        let base = if safety::in_harness() {
            safety::test_env("NFUA_WELCOME_FENCE")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir)
        } else {
            std::env::temp_dir()
        };
        let tmp = base.join(format!("nfua-welcome-look-{}", std::process::id()));
        let res = (|| -> Result<Value, String> {
            let Some(f) = build_preset(&c, &tmp)? else {
                return Ok(json!({}));
            };
            let cmd = safety::app_command("nfua-studio")
                .ok_or_else(|| "NFUA Studio is not installed.".to_string())?;
            let cs = cmd.to_string_lossy().into_owned();
            let fs_str = f.to_string_lossy().into_owned();
            run_json(&[&cs, "--apply-preset", &fs_str, "--plan"])
        })();
        let _ = fs::remove_dir_all(&tmp);
        match res {
            Ok(v) => {
                if let Some(parts) = v.get("parts").and_then(|p| p.as_object()) {
                    for (k, val) in parts {
                        let non_empty = match val {
                            Value::Bool(b) => *b,
                            Value::Object(m) => !m.is_empty(),
                            Value::Array(a) => !a.is_empty(),
                            Value::Null => false,
                            _ => true,
                        };
                        if non_empty {
                            changes.insert(k.clone(), val.clone());
                        }
                    }
                }
                if let Some(sk) = v.get("skipped").and_then(|s| s.as_object()) {
                    skipped = sk.clone();
                }
                if let Some(ns) = v.get("notes").and_then(|n| n.as_array()) {
                    for n in ns {
                        if let Some(s) = n.as_str() {
                            notes.push(s.to_string());
                        }
                    }
                }
            }
            Err(e) => err = Some(e),
        }
    }

    let mut sm_plan = Value::Null;
    if let Some(ref style) = c.style {
        if let Some(want_sm) = startmenu_layout_for_style(style) {
            let (avail, cur) = current_startmenu_layout();
            if avail {
                sm_plan = json!({
                    "value": want_sm,
                    "current": cur,
                    "available": true,
                    "command": ["nfua-startmenu", "--set", format!("layout={want_sm}")],
                });
            } else {
                sm_plan = json!({
                    "value": want_sm,
                    "available": false,
                    "skipped": "NFUA Start menu is not installed",
                });
                notes.push(format!(
                    "NFUA Start menu is not installed; Start menu layout ({want_sm}) will be skipped."
                ));
            }
        }
    }

    let mut fi_plan = Value::Null;
    let mut is_plan = Value::Null;
    if let Some(ref fi) = c.folder_icons {
        let (avail, cur) = current_folder_icons();
        if avail {
            fi_plan = json!({
                "value": fi,
                "current": cur,
                "available": true,
                "command": ["nfua-explorer", "--set", format!("folder_icons={fi}")],
            });
        } else {
            fi_plan = json!({
                "value": fi,
                "available": false,
                "skipped": "NFUA Explorer is not installed",
            });
            notes.push(format!(
                "NFUA Explorer is not installed; folder style ({fi}) will be skipped."
            ));
        }
        if let Some(want_is) = icon_style_for_folder_style(fi) {
            let (is_avail, is_cur) = current_icon_style();
            if is_avail {
                is_plan = json!({
                    "value": want_is,
                    "current": is_cur,
                    "available": true,
                    "command": ["nfua-settings", "--set", format!("icon_style={want_is}")],
                });
            } else {
                is_plan = json!({
                    "value": want_is,
                    "available": false,
                    "skipped": "NFUA Settings is not installed",
                });
                notes.push(format!(
                    "NFUA Settings is not installed; Settings icon style ({want_is}) will be skipped."
                ));
            }
        }
    }

    let mut cr_plan = Value::Null;
    if let Some(cr) = c.corner_radius {
        let (avail, cur) = current_corner_radius();
        if avail {
            cr_plan = json!({
                "value": cr,
                "current": cur,
                "available": true,
                "command": ["nfua-frames", "--set", format!("corner_radius={cr}")],
            });
        } else {
            cr_plan = json!({
                "value": cr,
                "available": false,
                "skipped": "NFUA Frames is not installed",
            });
            notes.push(format!(
                "NFUA Frames is not installed; window corners ({cr} px) will be skipped."
            ));
        }
    }

    let mut ui_style_plan = Value::Null;
    if let Some(ref us) = c.ui_style {
        let cur = current_ui_style().as_str().to_string();
        ui_style_plan = json!({
            "value": us,
            "current": cur,
            "available": true,
            "file": theme::theme_file().to_string_lossy(),
        });
    }

    let mut live_wp_plan = Value::Null;
    if let Some(ref lw) = c.live_wallpaper {
        let cur = current_live_wallpaper();
        live_wp_plan = json!({
            "value": lw,
            "current": cur,
            "available": true,
            "file": desktop_config_path().to_string_lossy(),
        });
    }

    let nothing = err.is_none()
        && changes.is_empty()
        && ui_style_plan.is_null()
        && live_wp_plan.is_null()
        && sm_plan.is_null()
        && fi_plan.is_null()
        && is_plan.is_null()
        && cr_plan.is_null();

    let mut out = json!({
        "nothing": nothing,
        "changes": Value::Object(changes),
        "skipped": Value::Object(skipped),
        "notes": notes,
        "choice": c,
    });
    if !ui_style_plan.is_null() {
        out["ui_style"] = ui_style_plan;
    }
    if !live_wp_plan.is_null() {
        out["live_wallpaper"] = live_wp_plan;
    }
    if !sm_plan.is_null() {
        out["startmenu_layout"] = sm_plan;
    }
    if !fi_plan.is_null() {
        out["folder_icons"] = fi_plan;
    }
    if !is_plan.is_null() {
        out["icon_style"] = is_plan;
    }
    if !cr_plan.is_null() {
        out["corner_radius"] = cr_plan;
    }
    if let Some(e) = err {
        out["error"] = json!(e);
    }
    Ok(out)
}

pub fn apply(choice: &LookChoice) -> Result<Value, Refused> {
    safety::require()?;
    let c = match normal(choice) {
        Ok(v) => v,
        Err(e) => return Ok(json!({ "ok": false, "done": false, "error": e })),
    };
    if is_empty(&c) {
        return Ok(json!({ "ok": true, "done": false }));
    }
    let mut ok = true;
    let mut done = false;
    let mut out = Map::new();
    let mut errors: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    if has_studio_parts(&c) {
        match build_preset(&c, &state_folder()) {
            Ok(Some(f)) => {
                let f_str = f.to_string_lossy().into_owned();
                out.insert("file".into(), json!(f_str));
                if let Some(cmd) = safety::app_command("nfua-studio") {
                    let cs = cmd.to_string_lossy().into_owned();
                    match safety::run(&[&cs, "--apply-preset", &f_str], 180, false) {
                        Ok(r) if r.code == 0 => done = true,
                        Ok(r) => {
                            ok = false;
                            let msg = if !r.stderr.trim().is_empty() {
                                r.stderr.trim().to_string()
                            } else if !r.stdout.trim().is_empty() {
                                r.stdout.trim().to_string()
                            } else {
                                format!("exit {}", r.code)
                            };
                            errors.push(msg[..msg.len().min(300)].to_string());
                        }
                        Err(e) => {
                            ok = false;
                            errors.push(e.0);
                        }
                    }
                } else {
                    ok = false;
                    errors.push("NFUA Studio is not installed.".to_string());
                }
            }
            Ok(None) => {}
            Err(e) => {
                ok = false;
                errors.push(e);
            }
        }
    }

    if let Some(ref style) = c.style {
        if let Some(want_sm) = startmenu_layout_for_style(style) {
            if let Some(sm_cmd) = safety::app_command("nfua-startmenu") {
                let cs = sm_cmd.to_string_lossy().into_owned();
                let arg = format!("layout={want_sm}");
                match safety::run(&[&cs, "--set", &arg], 60, false) {
                    Ok(r) if r.code == 0 => {
                        done = true;
                        out.insert(
                            "startmenu_layout".into(),
                            json!({ "ok": true, "done": true, "value": want_sm }),
                        );
                    }
                    Ok(r) => {
                        ok = false;
                        let msg = if !r.stderr.trim().is_empty() {
                            r.stderr.trim().to_string()
                        } else {
                            format!("exit {}", r.code)
                        };
                        errors.push(format!("Start menu layout: {msg}"));
                        out.insert(
                            "startmenu_layout".into(),
                            json!({ "ok": false, "done": false, "error": msg, "value": want_sm }),
                        );
                    }
                    Err(e) => {
                        ok = false;
                        errors.push(e.0);
                    }
                }
            } else {
                let msg = "NFUA Start menu is not installed; Start menu layout skipped.";
                notes.push(msg.to_string());
                out.insert(
                    "startmenu_layout".into(),
                    json!({ "ok": true, "done": false, "skipped": true, "note": msg, "value": want_sm }),
                );
            }
        }
    }

    if let Some(ref fi) = c.folder_icons {
        if let Some(exp_cmd) = safety::app_command("nfua-explorer") {
            let cs = exp_cmd.to_string_lossy().into_owned();
            let arg = format!("folder_icons={fi}");
            match safety::run(&[&cs, "--set", &arg], 60, false) {
                Ok(r) if r.code == 0 => {
                    done = true;
                    out.insert(
                        "folder_icons".into(),
                        json!({ "ok": true, "done": true, "value": fi }),
                    );
                }
                Ok(r) => {
                    ok = false;
                    let msg = if !r.stderr.trim().is_empty() {
                        r.stderr.trim().to_string()
                    } else {
                        format!("exit {}", r.code)
                    };
                    errors.push(format!("Folder style: {msg}"));
                    out.insert(
                        "folder_icons".into(),
                        json!({ "ok": false, "done": false, "error": msg, "value": fi }),
                    );
                }
                Err(e) => {
                    ok = false;
                    errors.push(e.0);
                }
            }
        } else {
            let msg = "NFUA Explorer is not installed; folder style skipped.";
            notes.push(msg.to_string());
            out.insert(
                "folder_icons".into(),
                json!({ "ok": true, "done": false, "skipped": true, "note": msg, "value": fi }),
            );
        }

        if let Some(want_is) = icon_style_for_folder_style(fi) {
            if let Some(set_cmd) = safety::app_command("nfua-settings") {
                let cs = set_cmd.to_string_lossy().into_owned();
                let arg = format!("icon_style={want_is}");
                match safety::run(&[&cs, "--set", &arg], 60, false) {
                    Ok(r) if r.code == 0 => {
                        done = true;
                        out.insert(
                            "icon_style".into(),
                            json!({ "ok": true, "done": true, "value": want_is }),
                        );
                    }
                    Ok(r) => {
                        ok = false;
                        let msg = if !r.stderr.trim().is_empty() {
                            r.stderr.trim().to_string()
                        } else {
                            format!("exit {}", r.code)
                        };
                        errors.push(format!("Settings icon style: {msg}"));
                        out.insert(
                            "icon_style".into(),
                            json!({ "ok": false, "done": false, "error": msg, "value": want_is }),
                        );
                    }
                    Err(e) => {
                        ok = false;
                        errors.push(e.0);
                    }
                }
            } else {
                let msg = "NFUA Settings is not installed; Settings icon style skipped.";
                notes.push(msg.to_string());
                out.insert(
                    "icon_style".into(),
                    json!({ "ok": true, "done": false, "skipped": true, "note": msg, "value": want_is }),
                );
            }
        }
    }

    if let Some(cr) = c.corner_radius {
        if let Some(frm_cmd) = safety::app_command("nfua-frames") {
            let cs = frm_cmd.to_string_lossy().into_owned();
            let arg = format!("corner_radius={cr}");
            match safety::run(&[&cs, "--set", &arg], 120, false) {
                Ok(r) if r.code == 0 => {
                    done = true;
                    out.insert(
                        "corner_radius".into(),
                        json!({ "ok": true, "done": true, "value": cr }),
                    );
                }
                Ok(r) => {
                    ok = false;
                    let msg = if !r.stderr.trim().is_empty() {
                        r.stderr.trim().to_string()
                    } else {
                        format!("exit {}", r.code)
                    };
                    errors.push(format!("Window corners: {msg}"));
                    out.insert(
                        "corner_radius".into(),
                        json!({ "ok": false, "done": false, "error": msg, "value": cr }),
                    );
                }
                Err(e) => {
                    ok = false;
                    errors.push(e.0);
                }
            }
        } else {
            let msg = "NFUA Frames is not installed; window corners skipped.";
            notes.push(msg.to_string());
            out.insert(
                "corner_radius".into(),
                json!({ "ok": true, "done": false, "skipped": true, "note": msg, "value": cr }),
            );
        }
    }

    if let Some(ref us) = c.ui_style {
        if let Some(parsed) = UiStyle::from_str_opt(us) {
            match write_ui_style(parsed) {
                Ok(()) => {
                    done = true;
                    out.insert(
                        "ui_style".into(),
                        json!({ "ok": true, "done": true, "value": parsed.as_str() }),
                    );
                }
                Err(e) => {
                    ok = false;
                    errors.push(format!("Shell design: {}", e.0));
                    out.insert(
                        "ui_style".into(),
                        json!({ "ok": false, "done": false, "error": e.0, "value": parsed.as_str() }),
                    );
                }
            }
        }
    }

    if let Some(ref lw) = c.live_wallpaper {
        match write_live_wallpaper(lw) {
            Ok(()) => {
                done = true;
                out.insert(
                    "live_wallpaper".into(),
                    json!({ "ok": true, "done": true, "value": lw }),
                );
            }
            Err(e) => {
                ok = false;
                errors.push(format!("Live wallpaper: {}", e.0));
                out.insert(
                    "live_wallpaper".into(),
                    json!({ "ok": false, "done": false, "error": e.0, "value": lw }),
                );
            }
        }
    }

    out.insert("ok".into(), json!(ok));
    out.insert("done".into(), json!(done));
    if !notes.is_empty() {
        out.insert("notes".into(), json!(notes));
    }
    if !errors.is_empty() {
        out.insert("error".into(), json!(errors.join("; ")));
    }
    Ok(Value::Object(out))
}
