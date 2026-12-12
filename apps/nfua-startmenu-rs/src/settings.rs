//! Configuration, presets, taskbar geometry anchoring, and Beta 1.3 R36 Pinned Folders data model.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::ipc;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};

pub const APP: &str = "nfua-startmenu";
pub const ID: &str = "startmenu";
pub const MODERN_GAP_LOGICAL: i32 = 8;
pub const HEIGHT_MIN: i32 = 380;

pub const DEFAULT_PINNED: &[&str] = &[
    "nfua-explorer.desktop",
    "nfua-settings.desktop",
    "nfua-games.desktop",
    "nfua-calc.desktop",
    "nfua-notepad.desktop",
];

// ---------------------------------------------------------------------------
// Paths & Contract
// ---------------------------------------------------------------------------

pub fn config_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_STARTMENU_CONFIG") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::app_dir(XdgKind::Config, ID)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join(ID))
        .join("config.json")
}

pub fn usage_path() -> PathBuf {
    config_path()
        .parent()
        .map(|p| p.join("usage.json"))
        .unwrap_or_else(|| paths::xdg_base(XdgKind::Config).join("nfua/startmenu/usage.json"))
}

pub fn pins_dir() -> PathBuf {
    paths::xdg_base(XdgKind::Data)
        .join("nfua")
        .join(ID)
        .join("pins")
}

pub fn socket_path() -> PathBuf {
    if let Ok(s) = env::var("NFUA_STARTMENU_SERVER") {
        if !s.is_empty() {
            return if s.starts_with('/') {
                PathBuf::from(s)
            } else {
                paths::runtime_dir().join(format!("{s}.sock"))
            };
        }
    }
    let disp = ipc::display_id(None);
    paths::runtime_dir().join(format!("{APP}_{disp}.0.sock"))
}

pub fn state_file_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_STARTMENU_STATE_FILE") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::runtime_dir().join("nfua-startmenu.state")
}

pub fn write_state_file(open: bool) {
    let path = state_file_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = path.with_extension(format!("state.{}.tmp", std::process::id()));
    if fs::write(&tmp, if open { "open\n" } else { "closed\n" }).is_ok() {
        let _ = fs::rename(&tmp, &path);
    }
}

pub fn searchd_socket_path() -> PathBuf {
    for var in ["NFUA_SEARCH_SOCK", "NFUA_SEARCH_SOCKET"] {
        if let Ok(s) = env::var(var) {
            if !s.is_empty() {
                let p = PathBuf::from(&s);
                return if p.is_absolute() {
                    p
                } else {
                    paths::runtime_dir().join(format!("{s}.sock"))
                };
            }
        }
    }
    ipc::socket_path("nfua-search", false)
}

pub fn taskbar_geometry_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_TASKBAR_GEOMETRY_FILE") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::runtime_dir()
        .join("nfua")
        .join("taskbar")
        .join("geometry.json")
}

pub fn is_dryrun() -> bool {
    env::var("NFUA_STARTMENU_DRYRUN")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
        || paths::in_automation()
}

/// Power actions are ALWAYS refused when started from an automation session (or dry-run).
pub fn power_refused() -> bool {
    is_dryrun() || paths::in_automation()
}

pub fn display_user_raw() -> String {
    let u = env::var("USER").unwrap_or_else(|_| "User".into());
    if u.is_empty() {
        "User".into()
    } else {
        u
    }
}

pub fn home_dir() -> PathBuf {
    env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/tmp"))
}

/// Resolve a well-known user folder (`DOCUMENTS`, `PICTURES`, `VIDEOS`, `DOWNLOAD`, …)
/// from `user-dirs.dirs`, falling back to `~/<fallback>` when unset or missing.
pub fn xdg_user_dir(key: &str, fallback: &str) -> PathBuf {
    let home = home_dir();
    let cfg_home = env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    let raw = fs::read_to_string(cfg_home.join("user-dirs.dirs")).unwrap_or_default();
    parse_user_dir(&raw, key, &home).unwrap_or_else(|| home.join(fallback))
}

/// Pure parser for one `XDG_<KEY>_DIR="…"` line of a `user-dirs.dirs` file.
pub fn parse_user_dir(raw: &str, key: &str, home: &Path) -> Option<PathBuf> {
    let prefix = format!("XDG_{key}_DIR=");
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .find_map(|l| l.strip_prefix(&prefix))
        .map(|rest| {
            let v = rest.trim().trim_matches('"');
            match v.strip_prefix("$HOME") {
                Some(tail) => home.join(tail.trim_start_matches('/')),
                None => PathBuf::from(v),
            }
        })
        // `$HOME` itself means "disabled" for this folder: use the fallback instead.
        .filter(|p| !p.as_os_str().is_empty() && p != home)
}

/// Read window corner radius (`0..=12` logical px) from `nfua/frames/config.json`
/// (with legacy `nfua/frames/settings.json` fallback).
pub fn read_corner_radius() -> i32 {
    let mut cands = Vec::new();
    if let Ok(p) = env::var("NFUA_FRAMES_SETTINGS") {
        if !p.is_empty() {
            cands.push(PathBuf::from(p));
        }
    }
    let frames_dir = paths::xdg_base(XdgKind::Config).join("nfua").join("frames");
    cands.push(frames_dir.join("config.json"));
    cands.push(frames_dir.join("settings.json"));
    for path in cands {
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) {
                if let Some(v) = map.get("corner_radius").and_then(|v| v.as_i64()) {
                    return (v as i32).clamp(0, 12);
                }
            }
        }
    }
    0
}

#[derive(Debug, Clone)]
pub struct TaskbarGeo {
    pub edge: String,
    pub workarea: [i32; 4],
    pub shown_rect: [i32; 4],
    pub start_rect: [i32; 4],
    pub alignment: Option<String>,
}

pub fn read_taskbar_geometry() -> Option<TaskbarGeo> {
    let raw = fs::read_to_string(taskbar_geometry_path()).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let edge = val
        .get("edge")
        .and_then(|v| v.as_str())
        .unwrap_or("bottom")
        .to_string();
    let arr4 = |v: &Value| -> Option<[i32; 4]> {
        let a = v.as_array()?;
        if a.len() < 4 {
            return None;
        }
        Some([
            a[0].as_i64()? as i32,
            a[1].as_i64()? as i32,
            a[2].as_i64()? as i32,
            a[3].as_i64()? as i32,
        ])
    };
    let workarea = val
        .get("workarea")
        .and_then(arr4)
        .or_else(|| val.get("monitor").and_then(arr4))?;
    let shown_rect = val
        .get("shown_rect")
        .and_then(arr4)
        .or_else(|| val.get("rect").and_then(arr4))
        .unwrap_or([workarea[0], workarea[1] + workarea[3], workarea[2], 40]);
    let start_rect = val
        .get("parts")
        .and_then(|p| p.get("start"))
        .and_then(arr4)
        .unwrap_or([
            shown_rect[0],
            shown_rect[1],
            shown_rect[2].min(shown_rect[3]),
            shown_rect[2].min(shown_rect[3]),
        ]);
    let alignment = val
        .get("alignment")
        .and_then(|v| v.as_str())
        .filter(|&a| a == "left" || a == "center")
        .map(String::from);
    Some(TaskbarGeo {
        edge,
        workarea,
        shown_rect,
        start_rect,
        alignment,
    })
}

pub fn read_taskbar_alignment(geo: Option<&TaskbarGeo>) -> String {
    if let Some(g) = geo {
        if let Some(ref al) = g.alignment {
            return al.clone();
        }
    }
    let mut cands = Vec::new();
    if let Ok(p) = env::var("NFUA_TASKBAR_CONFIG") {
        if !p.is_empty() {
            cands.push(PathBuf::from(p));
        }
    }
    let tb_dir = paths::xdg_base(XdgKind::Config).join("nfua").join("taskbar");
    cands.push(tb_dir.join("config.json"));
    cands.push(tb_dir.join("settings.json"));
    for path in cands {
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) {
                if let Some(al) = map.get("alignment").and_then(|v| v.as_str()) {
                    if al == "left" || al == "center" {
                        return al.to_string();
                    }
                }
                return "center".into();
            }
        }
    }
    "center".into()
}

// ---------------------------------------------------------------------------
// Settings Table & Exact Presets (Matching Python `nfua-startmenu` 1:1)
// ---------------------------------------------------------------------------

pub fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "layout",
        KeySpec::word(
            "classic",
            &["classic", "modern"],
            "Start menu layout: classic (two-column) or modern (pinned grid with folders)",
        ),
    );
    t.insert(
        "modern_show_recent",
        KeySpec::bool(
            true,
            "Modern layout: show local Recent row (off = full-grid mode, Pinned fills 100% of card)",
        ),
    );
    // Compatibility alias for earlier Rust scripts/tests
    t.insert(
        "show_recent",
        KeySpec::bool(
            true,
            "Alias for modern_show_recent: show local Recent row in modern layout",
        ),
    );
    t.insert(
        "left_theme",
        KeySpec::word(
            "follow",
            &["follow", "light", "dark", "black"],
            "Left pane look: follow (shell dark/light), light, dark, or black",
        ),
    );
    t.insert(
        "category_icons",
        KeySpec::word(
            "multi",
            &["nfua", "multi", "classic"],
            "All Programs category icons: multi (multi-colour), nfua (one-colour), or classic",
        ),
    );
    t.insert(
        "hover_ms",
        KeySpec::int(50, 0, 1000, "Hover delay in ms for All Programs / Back, flyouts and submenus"),
    );
    t.insert(
        "home_max",
        KeySpec::int(11, 1, 18, "Programs on the first page (pinned + most used)"),
    );
    t.insert(
        "size_preset",
        KeySpec::word(
            "normal",
            &["compact", "normal", "large"],
            "Overall menu size preset: compact (443 px), normal (490 px) or large (470x560 px)",
        ),
    );
    // Compatibility alias for earlier Rust scripts/tests
    t.insert(
        "size",
        KeySpec::word(
            "normal",
            &["compact", "normal", "large"],
            "Alias for size_preset: compact, normal, or large",
        ),
    );
    t.insert("width", KeySpec::int(407, 360, 1000, "Classic menu width in logical px"));
    t.insert(
        "right_width",
        KeySpec::int(163, 120, 320, "Classic right column width in logical px"),
    );
    t.insert("height", KeySpec::int(490, 380, 1400, "Classic menu height in logical px"));
    t.insert(
        "row_height",
        KeySpec::int(32, 20, 64, "First-page program rows and All Programs row height"),
    );
    t.insert("icon_size", KeySpec::int(24, 16, 48, "First-page program icon size"));
    t.insert("font_px", KeySpec::int(13, 9, 24, "Menu text size in logical px"));
    t.insert(
        "font_role",
        KeySpec::word("ui", &["ui", "mono", "serif", "symbol"], "Shell font role"),
    );
    t.insert(
        "power_button",
        KeySpec::word(
            "shutdown",
            &["shutdown", "restart", "sleep", "lock", "logoff"],
            "Main power button action",
        ),
    );
    t.insert(
        "pinned",
        KeySpec::Names {
            default: DEFAULT_PINNED.iter().map(|s| (*s).to_string()).collect(),
            most: 128,
            max_len: 160,
            help: "Pinned programs in order (JSON list of launcher ids)".into(),
        },
    );
    t.insert(
        "hidden",
        KeySpec::Names {
            default: Vec::new(),
            most: 128,
            max_len: 160,
            help: "Programs removed from most-used list".into(),
        },
    );
    t.insert(
        "all_order",
        KeySpec::Names {
            default: Vec::new(),
            most: 256,
            max_len: 160,
            help: "Custom All Programs order".into(),
        },
    );
    t
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuLayout {
    Classic,
    Modern,
}

impl MenuLayout {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::Modern => "modern",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizePreset {
    Compact,
    Normal,
    Large,
}

impl SizePreset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Normal => "normal",
            Self::Large => "large",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ClassicPresetSpec {
    pub width: i32,
    pub right_width: i32,
    pub height: i32,
    pub row_height: i32,
    pub icon_size: i32,
    pub font_px: i32,
    pub row_list: i32,
    pub icon_list: i32,
}

pub fn classic_preset_spec(preset: SizePreset) -> ClassicPresetSpec {
    match preset {
        SizePreset::Compact => ClassicPresetSpec {
            width: 407,
            right_width: 163,
            height: 443,
            row_height: 28,
            icon_size: 22,
            font_px: 12,
            row_list: 24,
            icon_list: 18,
        },
        SizePreset::Normal => ClassicPresetSpec {
            width: 407,
            right_width: 163,
            height: 490,
            row_height: 32,
            icon_size: 24,
            font_px: 13,
            row_list: 28,
            icon_list: 22,
        },
        SizePreset::Large => ClassicPresetSpec {
            width: 470,
            right_width: 182,
            height: 560,
            row_height: 38,
            icon_size: 30,
            font_px: 15,
            row_list: 34,
            icon_list: 26,
        },
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ModernSpec {
    pub width: i32,
    pub height: i32,
    pub cols: usize,
    pub icon_px: i32,
    pub tile_h: i32,
    pub font_px: i32,
    pub label_px: i32,
    pub header_px: i32,
    pub search_h: i32,
    pub footer_h: i32,
    pub pad: i32,
    pub grid_gap: i32,
    pub recent_cols: usize,
    pub recent_rows: usize,
    pub recent_row_h: i32,
}

pub fn modern_preset_spec(preset: SizePreset) -> ModernSpec {
    match preset {
        SizePreset::Compact => ModernSpec {
            width: 540,
            height: 560,
            cols: 5,
            icon_px: 36,
            tile_h: 82,
            font_px: 12,
            label_px: 11,
            header_px: 13,
            search_h: 34,
            footer_h: 46,
            pad: 16,
            grid_gap: 4,
            recent_cols: 2,
            recent_rows: 2,
            recent_row_h: 44,
        },
        SizePreset::Normal => ModernSpec {
            width: 620,
            height: 640,
            cols: 6,
            icon_px: 40,
            tile_h: 88,
            font_px: 13,
            label_px: 11,
            header_px: 14,
            search_h: 38,
            footer_h: 50,
            pad: 20,
            grid_gap: 6,
            recent_cols: 2,
            recent_rows: 2,
            recent_row_h: 46,
        },
        SizePreset::Large => ModernSpec {
            width: 700,
            height: 720,
            cols: 6,
            icon_px: 48,
            tile_h: 102,
            font_px: 15,
            label_px: 12,
            header_px: 15,
            search_h: 42,
            footer_h: 56,
            pad: 22,
            grid_gap: 6,
            recent_cols: 2,
            recent_rows: 3,
            recent_row_h: 50,
        },
    }
}

// ---------------------------------------------------------------------------
// Pinned Folders Data Model (Beta 1.3 R36 — 1:1 with `modern_view.py`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedFolder {
    pub id: String,
    pub name: String,
    pub apps: Vec<String>,
}

impl PinnedFolder {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "apps": self.apps,
        })
    }
}

pub fn sanitize_pinned_folders(raw: Option<&Value>) -> Vec<PinnedFolder> {
    let Some(arr) = raw.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut used_ids: HashSet<String> = HashSet::new();
    for (idx, entry) in arr.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let name = obj
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().chars().take(48).collect::<String>())
            .unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        let Some(raw_apps) = obj.get("apps").and_then(|v| v.as_array()) else {
            continue;
        };
        let mut apps = Vec::new();
        let mut seen = HashSet::new();
        for a in raw_apps {
            if let Some(s) = a.as_str() {
                if s.ends_with(".desktop") && !s.contains('/') && seen.insert(s.to_string()) {
                    apps.push(s.to_string());
                }
            }
        }
        if apps.is_empty() {
            continue;
        }
        let mut fid = obj
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if fid.is_empty() || used_ids.contains(&fid) {
            let mut n = idx + 1;
            while used_ids.contains(&format!("folder-{n}")) {
                n += 1;
            }
            fid = format!("folder-{n}");
        }
        used_ids.insert(fid.clone());
        out.push(PinnedFolder {
            id: fid,
            name,
            apps,
        });
    }
    out
}

pub fn pinned_folders_to_json(folders: &[PinnedFolder]) -> Value {
    Value::Array(folders.iter().map(PinnedFolder::to_json).collect())
}

fn clean_pins(pinned: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for id in pinned {
        if !id.is_empty() && seen.insert(id.clone()) {
            out.push(id.clone());
        }
    }
    out
}

fn next_folder_id(folders: &[PinnedFolder]) -> String {
    let used: HashSet<&str> = folders.iter().map(|f| f.id.as_str()).collect();
    let mut n = 1usize;
    while used.contains(format!("folder-{n}").as_str()) {
        n += 1;
    }
    format!("folder-{n}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModernTileEntry {
    App(String),
    Folder {
        id: String,
        name: String,
        app_ids: Vec<String>,
    },
}

/// Resolve ordered Modern Grid tiles from flat `pinned` + `pinned_folders` against available app IDs.
pub fn resolve_modern_tiles(
    pinned: &[String],
    folders: &[PinnedFolder],
    available: &HashSet<&str>,
) -> Vec<ModernTileEntry> {
    let mut app_to_folder: HashMap<&str, usize> = HashMap::new();
    for (fi, f) in folders.iter().enumerate() {
        for aid in &f.apps {
            app_to_folder.entry(aid.as_str()).or_insert(fi);
        }
    }

    let mut tiles = Vec::new();
    let mut emitted_folders: HashSet<String> = HashSet::new();
    let mut emitted_apps: HashSet<String> = HashSet::new();

    let emit_folder = |f: &PinnedFolder,
                       tiles: &mut Vec<ModernTileEntry>,
                       emitted_folders: &mut HashSet<String>,
                       emitted_apps: &mut HashSet<String>| {
        if !emitted_folders.insert(f.id.clone()) {
            return;
        }
        let mut r_ids = Vec::new();
        for aid in &f.apps {
            if emitted_apps.contains(aid) || !available.contains(aid.as_str()) {
                continue;
            }
            emitted_apps.insert(aid.clone());
            r_ids.push(aid.clone());
        }
        if !r_ids.is_empty() {
            tiles.push(ModernTileEntry::Folder {
                id: f.id.clone(),
                name: f.name.clone(),
                app_ids: r_ids,
            });
        }
    };

    for aid in clean_pins(pinned) {
        if let Some(&fi) = app_to_folder.get(aid.as_str()) {
            emit_folder(&folders[fi], &mut tiles, &mut emitted_folders, &mut emitted_apps);
            continue;
        }
        if emitted_apps.contains(&aid) || !available.contains(aid.as_str()) {
            continue;
        }
        emitted_apps.insert(aid.clone());
        tiles.push(ModernTileEntry::App(aid));
    }

    for f in folders {
        if !emitted_folders.contains(&f.id) {
            emit_folder(f, &mut tiles, &mut emitted_folders, &mut emitted_apps);
        }
    }

    tiles
}

pub fn group_into_folder(
    pinned: &[String],
    folders: &[PinnedFolder],
    source_id: &str,
    target_id: Option<&str>,
    name: &str,
) -> (Vec<String>, Vec<PinnedFolder>, String) {
    let pins = clean_pins(pinned);
    let members: Vec<String> = match target_id {
        Some(tid) if !tid.is_empty() && tid != source_id => {
            vec![tid.to_string(), source_id.to_string()]
        }
        _ => vec![source_id.to_string()],
    };
    let mut flds: Vec<PinnedFolder> = folders
        .iter()
        .cloned()
        .map(|mut f| {
            f.apps.retain(|a| !members.contains(a));
            f
        })
        .filter(|f| !f.apps.is_empty())
        .collect();

    let anchor = target_id
        .and_then(|t| pins.iter().position(|p| p == t))
        .or_else(|| pins.iter().position(|p| p == source_id))
        .unwrap_or(pins.len());

    let removed_before = pins[..anchor]
        .iter()
        .filter(|p| members.contains(p))
        .count();
    let mut rest: Vec<String> = pins
        .into_iter()
        .filter(|p| !members.contains(p))
        .collect();
    let insert_at = anchor.saturating_sub(removed_before).min(rest.len());
    for (off, mid) in members.iter().enumerate() {
        rest.insert(insert_at + off, mid.clone());
    }

    let fid = next_folder_id(&flds);
    let clean_name: String = name.trim().chars().take(48).collect();
    let final_name = if clean_name.is_empty() {
        "New folder".to_string()
    } else {
        clean_name
    };
    flds.push(PinnedFolder {
        id: fid.clone(),
        name: final_name,
        apps: members,
    });
    (rest, flds, fid)
}

pub fn add_to_folder(
    pinned: &[String],
    folders: &[PinnedFolder],
    app_id: &str,
    folder_id: &str,
) -> (Vec<String>, Vec<PinnedFolder>) {
    let mut pins = clean_pins(pinned);
    let mut flds: Vec<PinnedFolder> = folders.to_vec();
    if !flds.iter().any(|f| f.id == folder_id) || app_id.is_empty() {
        return (pins, flds);
    }
    for f in &mut flds {
        if f.id != folder_id {
            f.apps.retain(|a| a != app_id);
        }
    }
    flds.retain(|f| !f.apps.is_empty() || f.id == folder_id);
    let mut target_apps = Vec::new();
    if let Some(target) = flds.iter_mut().find(|f| f.id == folder_id) {
        if !target.apps.iter().any(|a| a == app_id) {
            target.apps.push(app_id.to_string());
        }
        target_apps = target.apps.clone();
    }
    pins.retain(|p| p != app_id);
    let pos = target_apps
        .iter()
        .filter(|a| a.as_str() != app_id)
        .filter_map(|a| pins.iter().position(|p| p == a))
        .max()
        .map(|m| m + 1)
        .unwrap_or(pins.len());
    pins.insert(pos.min(pins.len()), app_id.to_string());
    (pins, flds)
}

pub fn remove_from_folder(
    pinned: &[String],
    folders: &[PinnedFolder],
    app_id: &str,
    folder_id: &str,
) -> (Vec<String>, Vec<PinnedFolder>) {
    let mut pins = clean_pins(pinned);
    let mut flds: Vec<PinnedFolder> = folders.to_vec();
    let remaining = if let Some(target) = flds.iter_mut().find(|f| f.id == folder_id) {
        if !target.apps.iter().any(|a| a == app_id) {
            return (pins, flds);
        }
        target.apps.retain(|a| a != app_id);
        target.apps.clone()
    } else {
        return (pins, flds);
    };
    flds.retain(|f| !f.apps.is_empty());
    pins.retain(|p| p != app_id);
    let pos = remaining
        .iter()
        .filter_map(|a| pins.iter().position(|p| p == a))
        .max()
        .map(|m| m + 1)
        .unwrap_or(pins.len());
    pins.insert(pos.min(pins.len()), app_id.to_string());
    (pins, flds)
}

pub fn rename_folder(folders: &[PinnedFolder], folder_id: &str, new_name: &str) -> Vec<PinnedFolder> {
    let clean: String = new_name.trim().chars().take(48).collect();
    let mut flds = folders.to_vec();
    if clean.is_empty() {
        return flds;
    }
    if let Some(f) = flds.iter_mut().find(|f| f.id == folder_id) {
        f.name = clean;
    }
    flds
}

pub fn ungroup_folder(
    pinned: &[String],
    folders: &[PinnedFolder],
    folder_id: &str,
) -> (Vec<String>, Vec<PinnedFolder>) {
    let pins = clean_pins(pinned);
    let flds = folders
        .iter()
        .filter(|f| f.id != folder_id)
        .cloned()
        .collect();
    (pins, flds)
}

pub fn move_tile_to_front(
    pinned: &[String],
    folders: &[PinnedFolder],
    is_folder: bool,
    tile_id: &str,
) -> Vec<String> {
    let pins = clean_pins(pinned);
    let block: Vec<String> = if is_folder {
        folders
            .iter()
            .find(|f| f.id == tile_id)
            .map(|f| f.apps.clone())
            .unwrap_or_default()
    } else if !tile_id.is_empty() {
        vec![tile_id.to_string()]
    } else {
        Vec::new()
    };
    if block.is_empty() {
        return pins;
    }
    let mut out = block.clone();
    for p in pins {
        if !block.contains(&p) {
            out.push(p);
        }
    }
    out
}

pub fn reorder_tile(
    pinned: &[String],
    folders: &[PinnedFolder],
    tiles: &[ModernTileEntry],
    from_idx: usize,
    mut to_idx: usize,
) -> Vec<String> {
    let pins = clean_pins(pinned);
    if tiles.is_empty() || from_idx >= tiles.len() {
        return pins;
    }
    to_idx = to_idx.min(tiles.len());
    if to_idx == from_idx || to_idx == from_idx + 1 {
        return pins;
    }
    let fby: HashMap<&str, &PinnedFolder> = folders.iter().map(|f| (f.id.as_str(), f)).collect();
    let mut blocks: Vec<Vec<String>> = tiles
        .iter()
        .map(|t| match t {
            ModernTileEntry::App(id) => vec![id.clone()],
            ModernTileEntry::Folder { id, app_ids, .. } => fby
                .get(id.as_str())
                .map(|f| f.apps.clone())
                .unwrap_or_else(|| app_ids.clone()),
        })
        .collect();
    let moved = blocks.remove(from_idx);
    if to_idx > from_idx {
        to_idx -= 1;
    }
    blocks.insert(to_idx.min(blocks.len()), moved);
    let mut visible = Vec::new();
    for blk in blocks {
        for aid in blk {
            if !visible.contains(&aid) {
                visible.push(aid);
            }
        }
    }
    for p in pins {
        if !visible.contains(&p) {
            visible.push(p);
        }
    }
    visible
}

// ---------------------------------------------------------------------------
// Effective Settings
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct MenuSettings {
    pub layout: MenuLayout,
    pub size: SizePreset,
    pub modern_show_recent: bool,
    pub left_theme: String,
    pub category_icons: String,
    pub hover_ms: i32,
    pub home_max: usize,
    pub width: i32,
    pub right_width: i32,
    pub height: i32,
    pub row_height: i32,
    pub icon_size: i32,
    pub font_px: i32,
    pub row_list: i32,
    pub icon_list: i32,
    pub power_button: String,
    pub pinned: Vec<String>,
    pub pinned_folders: Vec<PinnedFolder>,
    pub hidden: HashSet<String>,
    pub all_order: Vec<String>,
    pub folder_order: HashMap<String, Vec<String>>,
    pub corner_radius: i32,
}

impl MenuSettings {
    pub fn from_raw(raw: &Map<String, Value>, table: &KeyTable) -> Self {
        let eff = table.effective(raw);
        let get_str = |k: &str, d: &str| {
            eff.get(k)
                .and_then(|v| v.as_str())
                .unwrap_or(d)
                .to_string()
        };
        let get_i32 = |k: &str, d: i32| {
            eff.get(k)
                .and_then(|v| v.as_i64())
                .unwrap_or(d as i64) as i32
        };

        let layout = match get_str("layout", "classic").as_str() {
            "modern" => MenuLayout::Modern,
            _ => MenuLayout::Classic,
        };

        // Respect canonical `size_preset`, falling back to alias `size`
        let preset_str = if raw.contains_key("size_preset") {
            get_str("size_preset", "normal")
        } else if raw.contains_key("size") {
            get_str("size", "normal")
        } else {
            "normal".to_string()
        };
        let size = match preset_str.as_str() {
            "compact" => SizePreset::Compact,
            "large" => SizePreset::Large,
            _ => SizePreset::Normal,
        };

        // Respect canonical `modern_show_recent`, falling back to alias `show_recent`
        let modern_show_recent = if raw.contains_key("modern_show_recent") {
            eff.get("modern_show_recent")
                .and_then(|v| v.as_bool())
                .unwrap_or(true)
        } else if raw.contains_key("show_recent") {
            eff.get("show_recent")
                .and_then(|v| v.as_bool())
                .unwrap_or(true)
        } else {
            true
        };

        let cp = classic_preset_spec(size);
        let width = if raw.contains_key("width") {
            get_i32("width", cp.width)
        } else {
            cp.width
        };
        let right_width = if raw.contains_key("right_width") {
            get_i32("right_width", cp.right_width)
        } else {
            cp.right_width
        };
        let height = if raw.contains_key("height") {
            get_i32("height", cp.height)
        } else {
            cp.height
        };
        let row_height = if raw.contains_key("row_height") {
            get_i32("row_height", cp.row_height)
        } else {
            cp.row_height
        };
        let icon_size = if raw.contains_key("icon_size") {
            get_i32("icon_size", cp.icon_size)
        } else {
            cp.icon_size
        }
        .min((row_height - 2).max(16));
        let font_px = if raw.contains_key("font_px") {
            get_i32("font_px", cp.font_px)
        } else {
            cp.font_px
        };

        let pinned: Vec<String> = raw
            .get("pinned")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_else(|| DEFAULT_PINNED.iter().map(|s| (*s).to_string()).collect());

        let pinned_folders = sanitize_pinned_folders(raw.get("pinned_folders"));

        let hidden: HashSet<String> = raw
            .get("hidden")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();

        let all_order: Vec<String> = raw
            .get("all_order")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();

        let mut folder_order: HashMap<String, Vec<String>> = HashMap::new();
        if let Some(obj) = raw.get("folder_order").and_then(|v| v.as_object()) {
            for (k, v) in obj {
                if let Some(arr) = v.as_array() {
                    let ids: Vec<String> = arr
                        .iter()
                        .filter_map(|it| it.as_str().map(String::from))
                        .collect();
                    if !ids.is_empty() {
                        folder_order.insert(k.clone(), ids);
                    }
                }
            }
        }

        let home_max_raw = if raw.contains_key("home_max") {
            get_i32("home_max", 11)
        } else if let Some(v) = raw
            .get("home_rows")
            .or_else(|| raw.get("recent_count"))
            .and_then(|v| v.as_i64())
        {
            v as i32
        } else {
            11
        };

        Self {
            layout,
            size,
            modern_show_recent,
            left_theme: get_str("left_theme", "follow"),
            category_icons: get_str("category_icons", "multi"),
            hover_ms: get_i32("hover_ms", 50).clamp(0, 1000),
            home_max: home_max_raw.clamp(1, 18) as usize,
            width,
            right_width,
            height,
            row_height,
            icon_size,
            font_px,
            row_list: cp.row_list,
            icon_list: cp.icon_list.min((cp.row_list - 2).max(16)),
            power_button: get_str("power_button", "shutdown"),
            pinned,
            pinned_folders,
            hidden,
            all_order,
            folder_order,
            corner_radius: read_corner_radius(),
        }
    }

    pub fn modern_spec(&self) -> ModernSpec {
        modern_preset_spec(self.size)
    }

    pub fn window_logical_size(&self, work_w: Option<i32>, work_h: Option<i32>) -> (i32, i32) {
        match self.layout {
            MenuLayout::Classic => {
                let left_w = (self.width - self.right_width - 6).max(200);
                let w = 4 + left_w + 1 + self.right_width + 1;
                let h = match work_h {
                    Some(av) if av > 0 => self.height.min(av).max(HEIGHT_MIN),
                    _ => self.height,
                };
                (w, h)
            }
            MenuLayout::Modern => {
                let spec = self.modern_spec();
                let mut w = spec.width;
                let mut h = spec.height;
                if let Some(ww) = work_w {
                    if ww > 0 {
                        w = w.min(ww - 16).max(440);
                    }
                }
                if let Some(wh) = work_h {
                    if wh > 0 {
                        let avail = (wh - MODERN_GAP_LOGICAL).max(HEIGHT_MIN);
                        h = h.min(avail).max(HEIGHT_MIN);
                    }
                }
                (w, h)
            }
        }
    }
}

/// Compute screen-px window rect anchored cleanly to taskbar geometry (both Classic & Modern).
#[cfg(test)]
pub(crate) static I18N_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn compute_window_rect(
    cfg: &MenuSettings,
    screen_w: i32,
    screen_h: i32,
    scale: f32,
) -> [i32; 4] {
    let px = |logical: i32| (logical as f32 * scale).round() as i32;
    let tb = read_taskbar_geometry();
    let (work_w_log, work_h_log) = match &tb {
        Some(g) => (
            Some(((g.workarea[2] as f32) / scale).floor() as i32),
            Some(((g.workarea[3] as f32) / scale).floor() as i32),
        ),
        None => (
            Some(((screen_w as f32) / scale).floor() as i32),
            Some((((screen_h - px(40)) as f32) / scale).floor() as i32),
        ),
    };

    let (lw, lh) = cfg.window_logical_size(work_w_log, work_h_log);
    let pw = px(lw).min(screen_w - px(8)).max(px(320));
    let ph = px(lh).min(screen_h - px(8)).max(px(320));

    if let Some(g) = tb {
        let [wx, wy, ww, wh] = g.workarea;
        let [bx, by, bw, bh] = g.shown_rect;
        let [sx, sy, sw, sh] = g.start_rect;
        let align = read_taskbar_alignment(Some(&g));
        let (x, y) = match cfg.layout {
            MenuLayout::Classic => {
                let centred = align == "center";
                match g.edge.as_str() {
                    "top" => (
                        if centred { sx + (sw - pw) / 2 } else { sx },
                        by + bh,
                    ),
                    "left" => (
                        bx + bw,
                        if centred { sy + (sh - ph) / 2 } else { sy },
                    ),
                    "right" => (
                        bx - pw,
                        if centred { sy + (sh - ph) / 2 } else { sy },
                    ),
                    _ => (
                        if centred { sx + (sw - pw) / 2 } else { sx },
                        by - ph,
                    ),
                }
            }
            MenuLayout::Modern => {
                let gap = px(MODERN_GAP_LOGICAL);
                let centred = align == "center";
                match g.edge.as_str() {
                    "top" => (
                        if centred { wx + (ww - pw) / 2 } else { sx },
                        by + bh + gap,
                    ),
                    "left" => (
                        bx + bw + gap,
                        if centred { wy + (wh - ph) / 2 } else { sy },
                    ),
                    "right" => (
                        bx - pw - gap,
                        if centred { wy + (wh - ph) / 2 } else { sy },
                    ),
                    _ => (
                        if centred { wx + (ww - pw) / 2 } else { sx },
                        by - ph - gap,
                    ),
                }
            }
        };
        let cx = x.clamp(wx, (wx + ww - pw).max(wx));
        let cy = y.clamp(wy, (wy + wh - ph).max(wy));
        [cx, cy, pw, ph]
    } else {
        let work_h = screen_h - px(40);
        let align = read_taskbar_alignment(None);
        match cfg.layout {
            MenuLayout::Classic => [0, (work_h - ph).max(0), pw, ph],
            MenuLayout::Modern => {
                let gap = px(MODERN_GAP_LOGICAL);
                let x = if align == "center" {
                    ((screen_w - pw) / 2).max(0)
                } else {
                    0
                };
                let y = (work_h - ph - gap).max(0);
                [x, y, pw, ph]
            }
        }
    }
}
