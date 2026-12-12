//! Data model, row layout, preview actions, formatting helpers, and launch actions
//! matching `nfua-search/flyout.py` and `nfua-search/launch.py` 1:1.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use nfua_common_rs::paths::{self, XdgKind};
use serde_json::Value;

use crate::placement::LayoutMode;

pub const TABS: [(&str, &str); 10] = [
    ("all", "All"),
    ("apps", "Apps"),
    ("documents", "Documents"),
    ("folders", "Folders"),
    ("pictures", "Pictures"),
    ("videos", "Videos"),
    ("music", "Music"),
    ("files", "Files"),
    ("settings", "Settings"),
    ("web", "Web"),
];

pub const TILE_W: i32 = 86;
pub const CHEV_W: i32 = 38;

#[derive(Debug, Clone, Copy)]
pub struct LayoutMetrics {
    pub tab_h: i32,
    pub box_h: i32,
    pub row_h: i32,
    pub best_h: i32,
    pub head_h: i32,
    pub tile_h: i32,
    pub act_h: i32,
    pub tab_pad: i32,
}

pub const FULL_METRICS: LayoutMetrics = LayoutMetrics {
    tab_h: 46,
    box_h: 44,
    row_h: 36,
    best_h: 62,
    head_h: 32,
    tile_h: 92,
    act_h: 34,
    tab_pad: 22,
};

pub const COMPACT_METRICS: LayoutMetrics = LayoutMetrics {
    tab_h: 38,
    box_h: 38,
    row_h: 30,
    best_h: 50,
    head_h: 26,
    tile_h: 84,
    act_h: 30,
    tab_pad: 16,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GlyphKind {
    Search,
    More,
    ChevronRight,
    ChevronLeft,
    ChevronDown,
    OpenExternal,
    RunAdmin,
    FolderOpen,
    Copy,
    Pin,
    Unpin,
    Globe,
    History,
    Calc,
    Doc,
    Folder,
    Play,
    App,
    Shortcut,
    Uninstall,
}

impl GlyphKind {
    pub fn slot_name(self) -> &'static str {
        match self {
            Self::Search => "symbol.search",
            Self::More => "symbol.more",
            Self::ChevronRight => "symbol.chevron-right",
            Self::ChevronLeft => "symbol.chevron-left",
            Self::ChevronDown => "symbol.chevron-down",
            Self::OpenExternal => "symbol.open-external",
            Self::RunAdmin => "symbol.run-admin",
            Self::FolderOpen => "symbol.folder-open",
            Self::Copy => "symbol.copy",
            Self::Pin => "symbol.pin",
            Self::Unpin => "symbol.unpin",
            Self::Globe => "symbol.globe",
            Self::History => "symbol.history",
            Self::Calc => "symbol.calculator",
            Self::Doc => "symbol.document",
            Self::Folder => "symbol.folder",
            Self::Play => "symbol.play",
            Self::App => "symbol.app",
            Self::Shortcut => "symbol.shortcut",
            Self::Uninstall => "symbol.uninstall",
        }
    }
}

#[derive(Debug, Clone)]
pub struct JumpAction {
    pub name: String,
    pub argv: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SearchItem {
    pub item_type: String,
    pub key: String,
    pub name: String,
    pub sub: String,
    pub icon: String,
    pub path: String,
    pub dir: String,
    pub kind: String,
    pub cat: String,
    pub size: u64,
    pub mtime: i64,
    pub match_how: String,
    pub content: bool,
    pub network: bool,
    pub url: String,
    pub value: String,
    pub unit: String,
    pub badge: String,
    pub color_rgb: Option<[u8; 3]>,
    pub swatch_colors: Vec<[u8; 3]>,
    pub meta_rows: Vec<(String, String)>,
    pub alt_value: String,
    pub third_value: String,
    pub cmd_kind: String,
    pub cmd_target: String,
    pub desktop: String,
    pub terminal: bool,
    pub install: bool,
    pub argv: Vec<String>,
    pub actions: Vec<JumpAction>,
}

fn parse_rgb_triple(v: &Value) -> Option<[u8; 3]> {
    let arr = v.as_array()?;
    if arr.len() < 3 {
        return None;
    }
    let r = u8::try_from(arr[0].as_u64()?).ok()?;
    let g = u8::try_from(arr[1].as_u64()?).ok()?;
    let b = u8::try_from(arr[2].as_u64()?).ok()?;
    Some([r, g, b])
}

impl SearchItem {
    pub fn from_palette(p: &crate::power_cmd::PaletteItem) -> Self {
        Self {
            item_type: p.item_type.clone(),
            key: p.key.clone(),
            name: p.name.clone(),
            sub: p.sub.clone(),
            cat: p.cat.clone(),
            value: p.value.clone(),
            unit: p.unit.clone(),
            badge: p.badge.clone(),
            color_rgb: p.color_rgb,
            swatch_colors: p.swatch_colors.clone(),
            meta_rows: p.meta_rows.clone(),
            alt_value: p.alt_value.clone(),
            third_value: p.third_value.clone(),
            cmd_kind: p.cmd_kind.clone(),
            cmd_target: p.cmd_target.clone(),
            argv: p.argv.clone(),
            ..Default::default()
        }
    }

    pub fn from_json(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let name = obj
            .get("name")
            .or_else(|| obj.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            return None;
        }
        let item_type = obj
            .get("type")
            .or_else(|| obj.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("file")
            .to_string();
        let path = obj
            .get("path")
            .or_else(|| obj.get("target"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let key = obj
            .get("key")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("{item_type}:{name}:{path}"));
        let dir = obj
            .get("dir")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                if !path.is_empty() {
                    Path::new(&path)
                        .parent()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default()
                } else {
                    String::new()
                }
            });
        let argv = obj
            .get("argv")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let actions = obj
            .get("actions")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|it| {
                        let nm = it.get("name").and_then(Value::as_str)?.to_string();
                        let av = it
                            .get("argv")
                            .and_then(Value::as_array)?
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect();
                        Some(JumpAction { name: nm, argv: av })
                    })
                    .collect()
            })
            .unwrap_or_default();

        // Format calculator display name cleanly if num_value is present
        let mut display_name = name;
        let value_str = obj
            .get("value")
            .and_then(|val| {
                val.as_str()
                    .map(str::to_string)
                    .or_else(|| val.as_f64().map(fmt_calc_number))
            })
            .unwrap_or_default();
        if item_type == "calc" {
            let unit = obj.get("unit").and_then(Value::as_str).unwrap_or("");
            let is_base_prefixed = value_str.starts_with("0x")
                || value_str.starts_with("0b")
                || value_str.starts_with("0o")
                || value_str.starts_with("-0x")
                || value_str.starts_with("-0b")
                || value_str.starts_with("-0o");
            if !is_base_prefixed {
                if let Some(nv) = obj
                    .get("num_value")
                    .and_then(Value::as_f64)
                    .or_else(|| value_str.parse::<f64>().ok())
                {
                    let formatted = fmt_calc_number(nv);
                    display_name = if unit.is_empty() {
                        format!("= {formatted}")
                    } else {
                        format!("= {formatted} {unit}")
                    };
                }
            }
        }

        let unit_str = obj
            .get("unit")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let badge = obj
            .get("badge")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let color_rgb = obj.get("color_rgb").and_then(parse_rgb_triple);
        let swatch_colors = obj
            .get("swatch_colors")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(parse_rgb_triple).collect())
            .unwrap_or_default();
        let meta_rows = obj
            .get("meta_rows")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|row| {
                        let pair = row.as_array()?;
                        if pair.len() < 2 {
                            return None;
                        }
                        let k = pair[0].as_str()?.to_string();
                        let val = pair[1].as_str()?.to_string();
                        Some((k, val))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let alt_value = obj
            .get("alt_value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let third_value = obj
            .get("third_value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let cmd_kind = obj
            .get("cmd_kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let cmd_target = obj
            .get("cmd_target")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        Some(Self {
            item_type,
            key,
            name: display_name,
            sub: obj
                .get("sub")
                .or_else(|| obj.get("subtitle"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            icon: obj
                .get("icon")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            path,
            dir,
            kind: obj
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            cat: obj
                .get("cat")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            size: obj.get("size").and_then(Value::as_u64).unwrap_or(0),
            mtime: obj.get("mtime").and_then(Value::as_i64).unwrap_or(0),
            match_how: obj
                .get("match")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            content: obj
                .get("content")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            network: obj
                .get("network")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            url: obj
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            value: value_str,
            unit: unit_str,
            badge,
            color_rgb,
            swatch_colors,
            meta_rows,
            alt_value,
            third_value,
            cmd_kind,
            cmd_target,
            desktop: obj
                .get("desktop")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            terminal: obj
                .get("terminal")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            install: obj
                .get("install")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            argv,
            actions,
        })
    }
}

#[derive(Debug, Clone)]
pub struct SearchGroup {
    pub cat: String,
    pub title: String,
    pub items: Vec<SearchItem>,
    pub more: usize,
}

#[derive(Debug, Clone, Default)]
pub struct SearchResponse {
    pub best: Option<SearchItem>,
    pub groups: Vec<SearchGroup>,
    pub items: Vec<SearchItem>,
    pub state: String,
    pub pending_content: u64,
    pub offline: bool,
    pub took_ms: f64,
}

#[derive(Debug, Clone, Default)]
pub struct HomeResponse {
    pub apps: Vec<SearchItem>,
    pub recent: Vec<SearchItem>,
    pub searches: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct DaemonStatus {
    pub state: String,
    pub entries: u64,
    pub manual_pause: bool,
    pub paused_reason: String,
    pub pending_content: u64,
    pub jobs_left: u64,
    pub memory_cap_on: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowKind {
    Header,
    Note,
    Tiles,
    Best,
    Item,
    Search,
}

#[derive(Debug, Clone)]
pub struct Row {
    pub kind: RowKind,
    pub y: i32,
    pub h: i32,
    pub title: String,
    pub cat: String,
    pub item: Option<SearchItem>,
    pub items: Vec<SearchItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitKind {
    Tab(usize),
    TabMore,
    More,
    Collapse,
    Head(usize),
    Row(usize),
    Chev(usize),
    Tile(usize, usize),
    Act(usize),
    Recent(usize),
    Box,
    Scrollbar,
}

#[derive(Debug, Clone, Copy)]
pub struct RectI {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl RectI {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy)]
pub struct HitZone {
    pub rect: RectI,
    pub kind: HitKind,
}

#[derive(Debug, Clone)]
pub struct ActionItem {
    pub id: String,
    pub label: String,
    pub glyph: GlyphKind,
}

pub fn fmt_calc_number(val: f64) -> String {
    if !val.is_finite() {
        return String::new();
    }
    if (val - val.round()).abs() < 1e-9 && val.abs() < 1e15 {
        format!("{}", val.round() as i64)
    } else {
        let s = format!("{val:.10}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

pub fn short_path(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let home = paths::home_dir();
    let hs = home.to_string_lossy();
    if path == hs.as_ref() {
        return "~".into();
    }
    if let Some(rest) = path.strip_prefix(hs.as_ref()) {
        if rest.starts_with('/') {
            return format!("~{rest}");
        }
    }
    path.to_string()
}

pub fn type_name(item: &SearchItem) -> String {
    if item.install {
        return "App Installer".into();
    }
    match item.item_type.as_str() {
        "app" => "App".into(),
        "setting" => "System settings".into(),
        "web" => "See web results".into(),
        "url" => "Web address".into(),
        "calc" => {
            if !item.badge.is_empty() && !item.unit.is_empty() {
                format!("Unit Converter ({})", item.unit)
            } else if !item.badge.is_empty() {
                "Unit Converter".into()
            } else {
                "Calculator".into()
            }
        }
        "color" => "Color Swatch".into(),
        "command" => match item.cmd_kind.as_str() {
            "theme" => "Theme Preset".into(),
            "lang" => "Display Language".into(),
            "wallpaper" => "Desktop Wallpaper".into(),
            _ => "Command".into(),
        },
        "folder" => "File folder".into(),
        _ => file_type_name(&item.name),
    }
}

pub fn file_type_name(name: &str) -> String {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "txt" | "text" | "log" => "Text Document".into(),
        "md" | "markdown" => "Markdown Document".into(),
        "pdf" => "PDF Document".into(),
        "doc" | "docx" | "odt" | "rtf" => "Document".into(),
        "xls" | "xlsx" | "ods" | "csv" => "Spreadsheet".into(),
        "ppt" | "pptx" | "odp" => "Presentation".into(),
        "png" => "PNG Image".into(),
        "jpg" | "jpeg" => "JPEG Image".into(),
        "webp" => "WebP Image".into(),
        "gif" => "GIF Image".into(),
        "svg" => "SVG Image".into(),
        "bmp" => "Bitmap Image".into(),
        "mp4" | "mkv" | "webm" | "avi" | "mov" => "Video File".into(),
        "mp3" | "flac" | "ogg" | "wav" | "opus" | "m4a" => "Audio File".into(),
        "zip" | "tar" | "gz" | "xz" | "7z" | "rar" | "zst" => "Compressed Archive".into(),
        "rs" => "Rust Source File".into(),
        "py" => "Python Script".into(),
        "js" | "mjs" | "cjs" => "JavaScript File".into(),
        "ts" | "tsx" => "TypeScript File".into(),
        "json" | "jsonl" => "JSON File".into(),
        "toml" | "yaml" | "yml" | "ini" | "conf" | "cfg" => "Configuration File".into(),
        "html" | "htm" => "HTML Document".into(),
        "css" | "scss" => "Style Sheet".into(),
        "sh" | "bash" | "zsh" => "Shell Script".into(),
        "c" | "h" | "cpp" | "hpp" => "C/C++ Source File".into(),
        "desktop" => "Application Shortcut".into(),
        "" => "File".into(),
        other => format!("{} File", other.to_ascii_uppercase()),
    }
}

pub fn fmt_size(n: u64) -> String {
    if n < 1024 {
        return format!("{n} bytes");
    }
    let kb = n as f64 / 1024.0;
    if kb < 1024.0 {
        return format!("{kb:.1} KB");
    }
    let mb = kb / 1024.0;
    if mb < 1024.0 {
        return format!("{mb:.1} MB");
    }
    format!("{:.2} GB", mb / 1024.0)
}

pub fn fmt_date(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    let t = ts as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let res = unsafe { libc::localtime_r(&t, &mut tm) };
    if res.is_null() {
        return String::new();
    }
    format!(
        "{:02}.{:02}.{:04} {:02}:{:02}",
        tm.tm_mday,
        tm.tm_mon + 1,
        tm.tm_year + 1900,
        tm.tm_hour,
        tm.tm_min
    )
}

pub fn fmt_thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    let len = s.len();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push('\u{00a0}');
        }
        out.push(ch);
    }
    out
}

#[allow(dead_code)]
pub fn subtitle(it: &SearchItem) -> String {
    if it.install {
        return if it.sub.is_empty() {
            "Install with App Installer".into()
        } else {
            it.sub.clone()
        };
    }
    match it.item_type.as_str() {
        "file" | "folder" => format!("{}  •  {}", type_name(it), short_path(&it.dir)),
        "app" | "setting" => type_name(it),
        _ => {
            if !it.sub.is_empty() {
                it.sub.clone()
            } else {
                type_name(it)
            }
        }
    }
}

#[allow(dead_code)]
pub fn row_extra(it: &SearchItem) -> String {
    if it.install {
        return "App Installer".into();
    }
    match it.item_type.as_str() {
        "file" | "folder" => {
            if it.match_how == "content" {
                format!("text inside • {}", short_path(&it.dir))
            } else {
                short_path(&it.dir)
            }
        }
        "web" => "- See web results".into(),
        "url" | "calc" | "color" | "command" => it.sub.clone(),
        _ => String::new(),
    }
}

pub fn index_status_text(st: &DaemonStatus, cfg_cap_on: bool) -> String {
    let mut text = match st.state.as_str() {
        "" => String::new(),
        "offline" => "Search service is not running".into(),
        "idle" | "updating" => format!("Indexing complete • {} items", fmt_thousands(st.entries)),
        "paused" => {
            let why = if st.paused_reason.is_empty() {
                "busy"
            } else {
                st.paused_reason.as_str()
            };
            format!("Indexing paused: {why}")
        }
        "indexing" => format!(
            "Indexing… {} items so far, {} folders queued",
            fmt_thousands(st.entries),
            st.jobs_left
        ),
        "reading contents" => format!(
            "Reading file contents… {} left • {} items",
            st.pending_content,
            fmt_thousands(st.entries)
        ),
        other => format!("Indexer: {other}"),
    };
    if !text.is_empty() && (st.memory_cap_on || cfg_cap_on) {
        text.push_str(" • memory cap on");
    }
    text
}

/// Build the flat list of left-column rows matching `flyout.py::_layout`.
#[allow(clippy::too_many_arguments)]
pub fn build_rows(
    text: &str,
    cat_idx: usize,
    mode: LayoutMode,
    metrics: LayoutMetrics,
    list_w: i32,
    home: Option<&HomeResponse>,
    res: Option<&SearchResponse>,
    note: &str,
) -> (Vec<Row>, i32) {
    let mut rows = Vec::new();
    let mut y = 6i32;
    let trimmed = text.trim();

    if trimmed.is_empty() {
        let apps = home.map(|h| h.apps.as_slice()).unwrap_or(&[]);
        if !apps.is_empty() {
            rows.push(Row {
                kind: RowKind::Header,
                y,
                h: metrics.head_h,
                title: "Top apps".into(),
                cat: String::new(),
                item: None,
                items: Vec::new(),
            });
            y += metrics.head_h;
            let max_tiles = ((list_w - 24) / (TILE_W + 6)).max(1) as usize;
            rows.push(Row {
                kind: RowKind::Tiles,
                y,
                h: metrics.tile_h,
                title: String::new(),
                cat: String::new(),
                item: None,
                items: apps.iter().take(max_tiles).cloned().collect(),
            });
            y += metrics.tile_h + 8;
        }
        let rec = home.map(|h| h.recent.as_slice()).unwrap_or(&[]);
        if !rec.is_empty() {
            rows.push(Row {
                kind: RowKind::Header,
                y,
                h: metrics.head_h,
                title: "Recent".into(),
                cat: String::new(),
                item: None,
                items: Vec::new(),
            });
            y += metrics.head_h;
            for it in rec {
                rows.push(Row {
                    kind: RowKind::Item,
                    y,
                    h: metrics.row_h,
                    title: String::new(),
                    cat: String::new(),
                    item: Some(it.clone()),
                    items: Vec::new(),
                });
                y += metrics.row_h;
            }
        }
        let srch = if mode == LayoutMode::Compact {
            home.map(|h| h.searches.as_slice()).unwrap_or(&[])
        } else {
            &[]
        };
        if !srch.is_empty() {
            rows.push(Row {
                kind: RowKind::Header,
                y,
                h: metrics.head_h,
                title: "Recent searches".into(),
                cat: String::new(),
                item: None,
                items: Vec::new(),
            });
            y += metrics.head_h;
            for q in srch {
                rows.push(Row {
                    kind: RowKind::Search,
                    y,
                    h: metrics.row_h,
                    title: q.clone(),
                    cat: String::new(),
                    item: None,
                    items: Vec::new(),
                });
                y += metrics.row_h;
            }
        }
        if apps.is_empty() && rec.is_empty() && srch.is_empty() {
            rows.push(Row {
                kind: RowKind::Note,
                y,
                h: metrics.head_h,
                title: "Start typing to search apps, files, settings and the web".into(),
                cat: String::new(),
                item: None,
                items: Vec::new(),
            });
            y += metrics.head_h;
        }
    } else if let Some(res) = res {
        let cat_id = TABS.get(cat_idx).map(|t| t.0).unwrap_or("all");
        let cat_lbl = TABS.get(cat_idx).map(|t| t.1).unwrap_or("All");
        if cat_id == "all" && res.items.is_empty() {
            if let Some(best) = &res.best {
                rows.push(Row {
                    kind: RowKind::Header,
                    y,
                    h: metrics.head_h,
                    title: "Best match".into(),
                    cat: String::new(),
                    item: None,
                    items: Vec::new(),
                });
                y += metrics.head_h;
                rows.push(Row {
                    kind: RowKind::Best,
                    y,
                    h: metrics.best_h,
                    title: String::new(),
                    cat: String::new(),
                    item: Some(best.clone()),
                    items: Vec::new(),
                });
                y += metrics.best_h + 4;
            }
            // A typed path (e.g. `~/Documents`) can come back both as the best match and inside
            // its own group: never list the same entry twice.
            let best_key = res.best.as_ref().map(|b| b.key.as_str()).filter(|k| !k.is_empty());
            for g in &res.groups {
                let items: Vec<&SearchItem> = g
                    .items
                    .iter()
                    .filter(|it| best_key != Some(it.key.as_str()))
                    .collect();
                if items.is_empty() {
                    continue;
                }
                let title = if g.more > 0 {
                    format!("{} ({}+)", g.title, items.len() + g.more)
                } else {
                    g.title.clone()
                };
                rows.push(Row {
                    kind: RowKind::Header,
                    y,
                    h: metrics.head_h,
                    title,
                    cat: g.cat.clone(),
                    item: None,
                    items: Vec::new(),
                });
                y += metrics.head_h;
                for it in items {
                    rows.push(Row {
                        kind: RowKind::Item,
                        y,
                        h: metrics.row_h,
                        title: String::new(),
                        cat: String::new(),
                        item: Some(it.clone()),
                        items: Vec::new(),
                    });
                    y += metrics.row_h;
                }
            }
        } else if !res.items.is_empty() {
            rows.push(Row {
                kind: RowKind::Header,
                y,
                h: metrics.head_h,
                title: "Best match".into(),
                cat: String::new(),
                item: None,
                items: Vec::new(),
            });
            y += metrics.head_h;
            rows.push(Row {
                kind: RowKind::Best,
                y,
                h: metrics.best_h,
                title: String::new(),
                cat: String::new(),
                item: Some(res.items[0].clone()),
                items: Vec::new(),
            });
            y += metrics.best_h + 4;
            if res.items.len() > 1 {
                rows.push(Row {
                    kind: RowKind::Header,
                    y,
                    h: metrics.head_h,
                    title: cat_lbl.into(),
                    cat: String::new(),
                    item: None,
                    items: Vec::new(),
                });
                y += metrics.head_h;
                for it in &res.items[1..] {
                    rows.push(Row {
                        kind: RowKind::Item,
                        y,
                        h: metrics.row_h,
                        title: String::new(),
                        cat: String::new(),
                        item: Some(it.clone()),
                        items: Vec::new(),
                    });
                    y += metrics.row_h;
                }
            }
        }

        if !rows
            .iter()
            .any(|r| matches!(r.kind, RowKind::Best | RowKind::Item))
        {
            let shown: String = trimmed.chars().take(40).collect();
            rows.push(Row {
                kind: RowKind::Note,
                y,
                h: metrics.head_h,
                title: format!("No results for \u{201c}{shown}\u{201d}"),
                cat: String::new(),
                item: None,
                items: Vec::new(),
            });
            y += metrics.head_h;
        }

        if note.is_empty() {
            let msg = match res.state.as_str() {
                "indexing" => "Still indexing: results may be incomplete".to_string(),
                "paused" => "Indexing is paused: results may be incomplete".to_string(),
                "reading contents" if res.pending_content >= 20 => format!(
                    "Still reading file contents ({} left): results may be incomplete",
                    res.pending_content
                ),
                _ => String::new(),
            };
            if !msg.is_empty() {
                rows.push(Row {
                    kind: RowKind::Note,
                    y: y + 4,
                    h: metrics.head_h,
                    title: msg,
                    cat: String::new(),
                    item: None,
                    items: Vec::new(),
                });
                y += metrics.head_h + 4;
            }
        }
    }

    if !note.is_empty() {
        rows.push(Row {
            kind: RowKind::Note,
            y: y + 4,
            h: metrics.head_h,
            title: note.to_string(),
            cat: String::new(),
            item: None,
            items: Vec::new(),
        });
        y += metrics.head_h + 4;
    }

    (rows, y + 6)
}

/// Build the preview pane & right-click action list for `item`.
pub fn build_actions(
    item: Option<&SearchItem>,
    pin_fail: Option<&(String, Instant)>,
) -> Vec<ActionItem> {
    let Some(it) = item else {
        return Vec::new();
    };
    let mut acts = Vec::new();
    match it.item_type.as_str() {
        "app" => {
            if it.install {
                acts.push(ActionItem {
                    id: "open".into(),
                    label: "Install".into(),
                    glyph: GlyphKind::OpenExternal,
                });
            } else {
                acts.push(ActionItem {
                    id: "open".into(),
                    label: "Open".into(),
                    glyph: GlyphKind::OpenExternal,
                });
                acts.push(ActionItem {
                    id: "admin".into(),
                    label: "Run as administrator".into(),
                    glyph: GlyphKind::RunAdmin,
                });
                if item_location(it).is_some() {
                    acts.push(ActionItem {
                        id: "location".into(),
                        label: "Open File Location".into(),
                        glyph: GlyphKind::FolderOpen,
                    });
                }
            }
            if let Some(pinned) = start_pinned(it) {
                let mut label = if pinned {
                    "Unpin from Start"
                } else {
                    "Pin to Start"
                };
                if let Some((ref fk, until)) = pin_fail {
                    if fk == &it.key && Instant::now() < *until {
                        label = "Could not pin to Start";
                    }
                }
                acts.push(ActionItem {
                    id: if pinned { "startunpin" } else { "startpin" }.into(),
                    label: label.into(),
                    glyph: if pinned { GlyphKind::Unpin } else { GlyphKind::Pin },
                });
            }
            if let Some(pinned) = taskbar_pinned(it) {
                acts.push(ActionItem {
                    id: if pinned { "unpin" } else { "pin" }.into(),
                    label: if pinned {
                        "Unpin from taskbar"
                    } else {
                        "Pin to taskbar"
                    }
                    .into(),
                    glyph: if pinned { GlyphKind::Unpin } else { GlyphKind::Pin },
                });
            }
            if !it.install {
                if !it.desktop.is_empty() || !it.argv.is_empty() {
                    acts.push(ActionItem {
                        id: "desktop_shortcut".into(),
                        label: "Create Desktop Shortcut".into(),
                        glyph: GlyphKind::Shortcut,
                    });
                }
                acts.push(ActionItem {
                    id: "uninstall".into(),
                    label: "Uninstall".into(),
                    glyph: GlyphKind::Uninstall,
                });
            }
            for (i, a) in it.actions.iter().enumerate() {
                acts.push(ActionItem {
                    id: format!("jump:{i}"),
                    label: a.name.clone(),
                    glyph: GlyphKind::Play,
                });
            }
        }
        "setting" => {
            acts.push(ActionItem {
                id: "open".into(),
                label: "Open".into(),
                glyph: GlyphKind::OpenExternal,
            });
        }
        "file" | "folder" => {
            acts.push(ActionItem {
                id: "open".into(),
                label: "Open".into(),
                glyph: GlyphKind::OpenExternal,
            });
            acts.push(ActionItem {
                id: "location".into(),
                label: "Open file location".into(),
                glyph: GlyphKind::FolderOpen,
            });
            acts.push(ActionItem {
                id: "copy".into(),
                label: "Copy path".into(),
                glyph: GlyphKind::Copy,
            });
        }
        "web" => {
            acts.push(ActionItem {
                id: "open".into(),
                label: "Open results in browser".into(),
                glyph: GlyphKind::Globe,
            });
        }
        "url" => {
            acts.push(ActionItem {
                id: "open".into(),
                label: "Open in browser".into(),
                glyph: GlyphKind::Globe,
            });
        }
        "calc" => {
            acts.push(ActionItem {
                id: "copy".into(),
                label: "Copy result".into(),
                glyph: GlyphKind::Copy,
            });
            if !it.alt_value.is_empty() && it.alt_value != it.value {
                acts.push(ActionItem {
                    id: "copy_alt".into(),
                    label: format!("Copy number ({})", it.alt_value),
                    glyph: GlyphKind::Copy,
                });
            }
            if !it.argv.is_empty() {
                acts.push(ActionItem {
                    id: "calc".into(),
                    label: "Open in Calculator".into(),
                    glyph: GlyphKind::Calc,
                });
            }
        }
        "color" => {
            acts.push(ActionItem {
                id: "copy".into(),
                label: format!("Copy HEX ({})", it.value),
                glyph: GlyphKind::Copy,
            });
            if !it.alt_value.is_empty() {
                acts.push(ActionItem {
                    id: "copy_alt".into(),
                    label: format!("Copy RGB ({})", it.alt_value),
                    glyph: GlyphKind::Copy,
                });
            }
            if !it.third_value.is_empty() {
                acts.push(ActionItem {
                    id: "copy_third".into(),
                    label: format!("Copy HSL ({})", it.third_value),
                    glyph: GlyphKind::Copy,
                });
            }
        }
        "command" => {
            let apply_label = match it.cmd_kind.as_str() {
                "theme" => "Apply theme",
                "lang" => "Switch language",
                "wallpaper" => "Apply wallpaper",
                _ => "Run command",
            };
            acts.push(ActionItem {
                id: "apply".into(),
                label: apply_label.into(),
                glyph: GlyphKind::Play,
            });
            let settings_label = match it.cmd_kind.as_str() {
                "theme" | "wallpaper" => Some("Open Personalization"),
                "lang" => Some("Open Language settings"),
                _ => None,
            };
            if let Some(lbl) = settings_label {
                acts.push(ActionItem {
                    id: "open_settings".into(),
                    label: lbl.into(),
                    glyph: GlyphKind::OpenExternal,
                });
            }
        }
        _ => {}
    }
    acts
}

pub fn item_location(it: &SearchItem) -> Option<String> {
    match it.item_type.as_str() {
        "file" | "folder" if !it.path.is_empty() => Some(it.path.clone()),
        "app" | "setting" => {
            if !it.desktop.is_empty() && Path::new(&it.desktop).exists() {
                return Some(it.desktop.clone());
            }
            it.argv
                .first()
                .and_then(|bin| find_on_path(bin))
                .map(|p| p.to_string_lossy().into_owned())
        }
        _ => None,
    }
}

fn find_on_path(bin: &str) -> Option<PathBuf> {
    let p = Path::new(bin);
    if p.is_absolute() {
        return if p.is_file() { Some(p.to_path_buf()) } else { None };
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(bin);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub fn start_pinned(it: &SearchItem) -> Option<bool> {
    if it.desktop.is_empty() {
        return None;
    }
    // Check if startmenu command or config exists
    let has_startmenu = find_on_path("nfua-startmenu").is_some()
        || paths::xdg_base(XdgKind::Config)
            .join("nfua")
            .join("startmenu")
            .exists();
    if !has_startmenu {
        return None;
    }
    let cfg_path = paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("startmenu")
        .join("config.json");
    let base = Path::new(&it.desktop)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let pinned = fs::read_to_string(cfg_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("pinned")?.as_array().cloned())
        .map(|arr| arr.iter().any(|x| x.as_str() == Some(base)))
        .unwrap_or(false);
    Some(pinned)
}

pub fn taskbar_pinned(it: &SearchItem) -> Option<bool> {
    if it.desktop.is_empty() {
        return None;
    }
    let has_bar = find_on_path("nfua-taskbar").is_some()
        || paths::xdg_base(XdgKind::Config)
            .join("nfua")
            .join("taskbar")
            .exists();
    if !has_bar {
        return None;
    }
    let cfg_path = paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("taskbar")
        .join("config.json");
    let base = Path::new(&it.desktop)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let stem = base.strip_suffix(".desktop").unwrap_or(base);
    let pins: Vec<String> = fs::read_to_string(cfg_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("tasks")?.get("pinned")?.as_array().cloned())
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_else(|| {
            vec![
                "nfua-explorer".into(),
                "google-chrome-canary".into(),
                "google-chrome".into(),
            ]
        });
    Some(pins.iter().any(|p| p == stem || p == &it.desktop || p == base))
}

#[derive(Debug, Default)]
pub struct Launcher {
    pub dryrun: bool,
    pub launched: Vec<Vec<String>>,
    pub admin_note: String,
}

impl Launcher {
    pub fn new(dryrun: bool) -> Self {
        Self {
            dryrun,
            launched: Vec::new(),
            admin_note: String::new(),
        }
    }

    pub fn run(&mut self, argv: &[String], cwd: Option<&Path>) -> bool {
        if argv.is_empty() {
            return false;
        }
        if self.dryrun {
            self.launched.push(argv.to_vec());
            if self.launched.len() > 40 {
                self.launched.drain(..20);
            }
            return true;
        }
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(dir) = cwd {
            if dir.is_dir() {
                cmd.current_dir(dir);
            }
        } else {
            cmd.current_dir(paths::home_dir());
        }
        let ok = paths::spawn_reaped(&mut cmd).is_ok();
        if ok {
            nfua_common_rs::x11::notify_app_starting(nfua_common_rs::x11::app_starting_timeout_ms(&argv[0]));
        }
        ok
    }

    pub fn open_item(&mut self, it: &SearchItem) -> bool {
        match it.item_type.as_str() {
            "app" | "setting" => {
                if it.argv.is_empty() {
                    return false;
                }
                let argv = if it.terminal {
                    terminal_argv(&it.argv)
                } else {
                    it.argv.clone()
                };
                self.run(&argv, None)
            }
            "folder" => {
                if find_on_path("nfua-explorer").is_some() {
                    self.run(&["nfua-explorer".into(), it.path.clone()], None)
                } else {
                    self.run(&["xdg-open".into(), it.path.clone()], None)
                }
            }
            "file" => {
                let cwd = Path::new(&it.path).parent();
                self.run(&["xdg-open".into(), it.path.clone()], cwd)
            }
            "web" | "url" => {
                let mut cmd = if !it.argv.is_empty() && find_on_path(&it.argv[0]).is_some() {
                    it.argv.clone()
                } else {
                    vec!["xdg-open".into()]
                };
                cmd.push(it.url.clone());
                self.run(&cmd, None)
            }
            _ => false,
        }
    }

    pub fn show_in_folder(&mut self, path: &str) -> bool {
        if self.dryrun || find_on_path("nfua-explorer").is_some() {
            return self.run(
                &["nfua-explorer".into(), "--select".into(), path.to_string()],
                None,
            );
        }
        let uri = format!("file://{}", percent_encode_path(path));
        if find_on_path("gdbus").is_some() {
            let escaped = uri.replace('\'', "\\'");
            return self.run(
                &[
                    "gdbus".into(),
                    "call".into(),
                    "--session".into(),
                    "--dest".into(),
                    "org.freedesktop.FileManager1".into(),
                    "--object-path".into(),
                    "/org/freedesktop/FileManager1".into(),
                    "--method".into(),
                    "org.freedesktop.FileManager1.ShowItems".into(),
                    format!("['{escaped}']"),
                    String::new(),
                ],
                None,
            );
        }
        let parent = Path::new(path)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".into());
        self.run(&["xdg-open".into(), parent], None)
    }

    pub fn create_desktop_shortcut(&mut self, it: &SearchItem) -> bool {
        if it.item_type != "app" || it.install {
            return false;
        }
        if self.dryrun {
            self.launched
                .push(vec!["create-desktop-shortcut".into(), it.name.clone()]);
            return true;
        }
        if paths::in_automation() {
            return false;
        }
        let desktop_dir = paths::home_dir().join("Desktop");
        create_desktop_shortcut_in_dir(&desktop_dir, it).is_ok()
    }

    pub fn uninstall_app(&mut self, it: &SearchItem) -> bool {
        if it.item_type != "app" || it.install {
            return false;
        }
        if !self.dryrun && paths::in_automation() {
            return false;
        }
        self.run(
            &["nfua-programs".into(), "--select".into(), it.name.clone()],
            None,
        )
    }

    pub fn start_pin(&mut self, it: &SearchItem, pin: bool) -> bool {
        if it.desktop.is_empty() {
            return false;
        }
        let verb = if pin { "--pin" } else { "--unpin" };
        let argv = vec!["nfua-startmenu".into(), verb.into(), it.desktop.clone()];
        if self.dryrun {
            self.launched.push(argv);
            return true;
        }
        Command::new("nfua-startmenu")
            .args([verb, &it.desktop])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    pub fn taskbar_pin(&mut self, it: &SearchItem, pin: bool) -> bool {
        if it.desktop.is_empty() {
            return false;
        }
        let verb = if pin { "--pin" } else { "--unpin" };
        self.run(
            &["nfua-taskbar".into(), verb.into(), it.desktop.clone()],
            None,
        )
    }

    pub fn run_as_admin(&mut self, it: &SearchItem) -> bool {
        if it.item_type != "app" || it.install || it.argv.is_empty() {
            return false;
        }
        if paths::in_automation() {
            self.admin_note =
                "not from an automation session (read-only guard): nothing was started".into();
            return false;
        }
        let pkexec = env::var("NFUA_SEARCH_PKEXEC")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| find_on_path("pkexec").map(|p| p.to_string_lossy().into_owned()));
        let Some(pk) = pkexec else {
            if !self.dryrun {
                self.admin_note = "pkexec (polkit) is not installed: nothing was started".into();
                return false;
            }
            let mut argv = vec!["pkexec".into(), "--disable-internal-agent".into()];
            argv.extend(it.argv.clone());
            return self.run(&argv, None);
        };
        let mut cmd = vec![pk];
        if !it.terminal {
            cmd.push("--disable-internal-agent".into());
        }
        cmd.push("/usr/bin/env".into());
        cmd.push(format!(
            "DISPLAY={}",
            env::var("DISPLAY").unwrap_or_else(|_| ":0".into())
        ));
        for k in [
            "XAUTHORITY",
            "QT_SCALE_FACTOR",
            "QT_SCREEN_SCALE_FACTORS",
            "GDK_SCALE",
            "LANG",
        ] {
            if let Ok(v) = env::var(k) {
                if !v.is_empty() {
                    cmd.push(format!("{k}={v}"));
                }
            }
        }
        cmd.extend(it.argv.clone());
        let final_cmd = if it.terminal {
            terminal_argv(&cmd)
        } else {
            cmd
        };
        self.admin_note.clear();
        self.run(&final_cmd, None)
    }

    pub fn execute_power(&mut self, kind: &str, target: &str) -> bool {
        let rep = crate::power_cmd::execute_power_command(kind, target, None, self.dryrun);
        self.admin_note = rep.message;
        if self.dryrun && rep.ok {
            self.launched
                .push(vec!["power-cmd".into(), kind.into(), target.into()]);
            if self.launched.len() > 40 {
                self.launched.drain(..20);
            }
        }
        rep.ok
    }
}

pub fn terminal_argv(argv: &[String]) -> Vec<String> {
    for (term, flag) in [
        ("xfce4-terminal", "-x"),
        ("x-terminal-emulator", "-e"),
        ("xterm", "-e"),
    ] {
        if find_on_path(term).is_some() {
            let mut out = vec![term.to_string(), flag.to_string()];
            out.extend_from_slice(argv);
            return out;
        }
    }
    argv.to_vec()
}

fn percent_encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn pin_fail_deadline() -> Instant {
    Instant::now() + Duration::from_secs(3)
}

fn sanitize_desktop_shortcut_stem(name: &str, fallback: &str) -> String {
    let raw = if name.trim().is_empty() {
        fallback
    } else {
        name.trim()
    };
    let stem = raw.strip_suffix(".desktop").unwrap_or(raw);
    let cleaned: String = stem
        .chars()
        .map(|c| match c {
            '/' | '\\' | '\0' | '\r' | '\n' => '-',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "Application".to_string()
    } else {
        trimmed.to_string()
    }
}

fn format_exec_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if arg.is_empty() || arg.chars().any(|c| c.is_whitespace() || c == '"' || c == '\\') {
                let escaped = arg.replace('\\', "\\\\").replace('"', "\\\"");
                format!("\"{escaped}\"")
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Copy an app's `.desktop` launcher (or generate a clean valid `[Desktop Entry]` when missing)
/// into `desktop_dir/<AppName>.desktop` with executable mode `0o755`.
pub fn create_desktop_shortcut_in_dir(
    desktop_dir: &Path,
    it: &SearchItem,
) -> Result<PathBuf, String> {
    fs::create_dir_all(desktop_dir).map_err(|e| format!("create desktop dir: {e}"))?;
    let stem = sanitize_desktop_shortcut_stem(&it.name, &it.key);
    let target = desktop_dir.join(format!("{stem}.desktop"));
    if !it.desktop.is_empty() && Path::new(&it.desktop).is_file() {
        fs::copy(&it.desktop, &target).map_err(|e| format!("copy desktop file: {e}"))?;
    } else {
        if it.argv.is_empty() {
            return Err("application has no Exec command".to_string());
        }
        let exec = format_exec_argv(&it.argv);
        let display_name = if it.name.trim().is_empty() {
            stem.as_str()
        } else {
            it.name.trim()
        };
        let mut body =
            format!("[Desktop Entry]\nType=Application\nName={display_name}\nExec={exec}\n");
        if !it.icon.trim().is_empty() {
            body.push_str(&format!("Icon={}\n", it.icon.trim()));
        }
        if it.terminal {
            body.push_str("Terminal=true\n");
        }
        fs::write(&target, body).map_err(|e| format!("write desktop file: {e}"))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod 0755: {e}"))?;
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_helpers() {
        assert_eq!(fmt_size(45), "45 bytes");
        assert_eq!(fmt_size(2048), "2.0 KB");
        assert_eq!(fmt_thousands(14820), "14\u{00a0}820");
        assert_eq!(file_type_name("Project Plan.txt"), "Text Document");
        assert_eq!(file_type_name("Quarterly Report.md"), "Markdown Document");
        assert_eq!(file_type_name("photo.png"), "PNG Image");
    }

    #[test]
    fn test_build_rows_home_and_query() {
        let home = HomeResponse {
            apps: vec![SearchItem {
                item_type: "app".into(),
                key: "app:calc".into(),
                name: "Calculator".into(),
                sub: String::new(),
                icon: "nfua-calc".into(),
                path: String::new(),
                dir: String::new(),
                kind: String::new(),
                cat: "apps".into(),
                size: 0,
                mtime: 0,
                match_how: String::new(),
                content: false,
                network: false,
                url: String::new(),
                value: String::new(),
                desktop: String::new(),
                terminal: false,
                install: false,
                argv: vec!["nfua-calc".into()],
                actions: Vec::new(),
                ..Default::default()
            }],
            recent: Vec::new(),
            searches: vec!["display".into()],
        };
        let (rows, h) = build_rows("", 0, LayoutMode::Full, FULL_METRICS, 371, Some(&home), None, "");
        assert!(h > 100);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, RowKind::Header);
        assert_eq!(rows[1].kind, RowKind::Tiles);
    }

    #[test]
    fn test_build_rows_never_lists_best_match_twice() {
        let folder = SearchItem::from_json(&serde_json::json!({
            "type": "folder", "key": "file:/h/Documents", "name": "Documents",
            "path": "/h/Documents", "dir": "/h", "cat": "folders"
        }))
        .unwrap();
        let other = SearchItem::from_json(&serde_json::json!({
            "type": "folder", "key": "file:/h/Docs old", "name": "Docs old",
            "path": "/h/Docs old", "dir": "/h", "cat": "folders"
        }))
        .unwrap();
        let web = SearchItem::from_json(&serde_json::json!({
            "type": "web", "key": "web:~/Documents", "name": "~/Documents", "cat": "web"
        }))
        .unwrap();
        let mk = |items: Vec<SearchItem>, more: usize| SearchGroup {
            cat: "folders".into(),
            title: "Folders".into(),
            items,
            more,
        };
        let res = SearchResponse {
            best: Some(folder.clone()),
            groups: vec![
                mk(vec![folder.clone()], 0),
                SearchGroup { cat: "web".into(), title: "Search the web".into(), items: vec![web], more: 0 },
            ],
            ..Default::default()
        };
        let (rows, _) = build_rows("~/Documents", 0, LayoutMode::Full, FULL_METRICS, 371, None, Some(&res), "");
        let keys: Vec<&str> = rows
            .iter()
            .filter_map(|r| r.item.as_ref().map(|i| i.key.as_str()))
            .collect();
        assert_eq!(keys, vec!["file:/h/Documents", "web:~/Documents"]);
        // The emptied "Folders" group drops its header too
        let heads: Vec<&str> = rows
            .iter()
            .filter(|r| r.kind == RowKind::Header)
            .map(|r| r.title.as_str())
            .collect();
        assert_eq!(heads, vec!["Best match", "Search the web"]);

        // Group keeps its other items, and the "(N+)" count excludes the duplicate
        let res = SearchResponse {
            best: Some(folder.clone()),
            groups: vec![mk(vec![folder, other], 3)],
            ..Default::default()
        };
        let (rows, _) = build_rows("doc", 0, LayoutMode::Full, FULL_METRICS, 371, None, Some(&res), "");
        let keys: Vec<&str> = rows
            .iter()
            .filter_map(|r| r.item.as_ref().map(|i| i.key.as_str()))
            .collect();
        assert_eq!(keys, vec!["file:/h/Documents", "file:/h/Docs old"]);
        assert!(rows.iter().any(|r| r.kind == RowKind::Header && r.title == "Folders (4+)"));
    }

    #[test]
    fn test_app_actions_include_shortcut_location_uninstall_and_create_shortcut_in_temp_dir() {
        let base = env::temp_dir().join(format!(
            "nfua-search-ui-shortcut-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let desktop_dir = base.join("Desktop");
        let src_desktop = base.join("demo-app.desktop");
        fs::create_dir_all(&base).unwrap();
        let src_body =
            "[Desktop Entry]\nType=Application\nName=Demo App\nExec=/usr/bin/demo-app %u\nIcon=demo-app\n";
        fs::write(&src_desktop, src_body).unwrap();

        let item = SearchItem {
            item_type: "app".into(),
            key: "app:demo-app".into(),
            name: "Demo App".into(),
            sub: String::new(),
            icon: "demo-app".into(),
            path: String::new(),
            dir: String::new(),
            kind: String::new(),
            cat: "apps".into(),
            size: 0,
            mtime: 0,
            match_how: String::new(),
            content: false,
            network: false,
            url: String::new(),
            value: String::new(),
            desktop: src_desktop.to_string_lossy().into_owned(),
            terminal: false,
            install: false,
            argv: vec!["/usr/bin/demo-app".into()],
            actions: Vec::new(),
            ..Default::default()
        };

        let acts = build_actions(Some(&item), None);
        assert!(acts
            .iter()
            .any(|a| a.id == "desktop_shortcut" && a.label == "Create Desktop Shortcut"));
        assert!(acts
            .iter()
            .any(|a| a.id == "location" && a.label == "Open File Location"));
        assert!(acts
            .iter()
            .any(|a| a.id == "uninstall" && a.label == "Uninstall"));

        // Dry-run launcher records expected commands without spawning real processes
        let mut launcher = Launcher::new(true);
        assert!(launcher.show_in_folder(&item.desktop));
        assert!(launcher.uninstall_app(&item));
        assert!(launcher.create_desktop_shortcut(&item));
        assert_eq!(
            launcher.launched[0],
            vec![
                "nfua-explorer".to_string(),
                "--select".to_string(),
                item.desktop.clone(),
            ]
        );
        assert_eq!(
            launcher.launched[1],
            vec![
                "nfua-programs".to_string(),
                "--select".to_string(),
                "Demo App".to_string(),
            ]
        );

        // 1. Copy existing .desktop file into Desktop/<AppName>.desktop with mode 0o755
        let copied = create_desktop_shortcut_in_dir(&desktop_dir, &item).unwrap();
        assert_eq!(copied, desktop_dir.join("Demo App.desktop"));
        assert_eq!(fs::read_to_string(&copied).unwrap(), src_body);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&copied).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }

        // 2. Generate valid .desktop entry when item.desktop is missing
        let mut gen_item = item.clone();
        gen_item.name = "Generated App".into();
        gen_item.desktop.clear();
        gen_item.argv = vec!["/opt/my app/run".into(), "--flag".into()];
        gen_item.terminal = true;
        let generated = create_desktop_shortcut_in_dir(&desktop_dir, &gen_item).unwrap();
        assert_eq!(generated, desktop_dir.join("Generated App.desktop"));
        let gen_body = fs::read_to_string(&generated).unwrap();
        assert!(gen_body.contains("[Desktop Entry]"));
        assert!(gen_body.contains("Type=Application"));
        assert!(gen_body.contains("Name=Generated App"));
        assert!(gen_body.contains("Exec=\"/opt/my app/run\" --flag"));
        assert!(gen_body.contains("Terminal=true"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&generated).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_power_palette_actions_unit_color_and_commands() {
        // Unit conversion keeps primary copy result + copy number alt
        let unit_p = crate::power_cmd::evaluate_unit_conversion("64 gb to mib").unwrap();
        let unit_it = SearchItem::from_palette(&unit_p);
        assert_eq!(type_name(&unit_it), "Unit Converter (MiB)");
        let unit_acts: Vec<String> = build_actions(Some(&unit_it), None)
            .into_iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(unit_acts, vec!["copy", "copy_alt"]);

        // Color swatch provides HEX, RGB, and HSL copy actions
        let col_p = crate::power_cmd::evaluate_color_inspector("rgb(0, 120, 215)").unwrap();
        let col_it = SearchItem::from_palette(&col_p);
        assert_eq!(type_name(&col_it), "Color Swatch");
        let col_acts: Vec<String> = build_actions(Some(&col_it), None)
            .into_iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(col_acts, vec!["copy", "copy_alt", "copy_third"]);

        // Theme / Lang / Wallpaper commands expose 1-keypress apply + settings
        let cmds = crate::power_cmd::evaluate_os_commands("theme warm cream");
        let th_it = SearchItem::from_palette(&cmds[0]);
        assert_eq!(type_name(&th_it), "Theme Preset");
        let th_acts: Vec<String> = build_actions(Some(&th_it), None)
            .into_iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(th_acts, vec!["apply", "open_settings"]);

        let mut launcher = Launcher::new(true);
        assert!(launcher.execute_power("theme", "warm-cream"));
        assert!(launcher.execute_power("lang", "uk"));
        assert!(launcher.execute_power("wallpaper", "borealis"));
        assert_eq!(launcher.launched.len(), 3);
        assert_eq!(
            launcher.launched[0],
            vec!["power-cmd".to_string(), "theme".into(), "warm-cream".into()]
        );
    }
}
