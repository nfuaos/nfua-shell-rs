//! Settings, MRU history, window geometry persistence, and taskbar corner placement
//! matching `nfua-run`'s `wire.py` and `hooks.py` contracts.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::ipc;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::x11::Rect;
use serde_json::{json, Map, Value};

pub const APP: &str = "nfua-run";
pub const ID: &str = "run";
pub const HISTORY_CAP: i64 = 26;

#[derive(Debug, Clone)]
pub struct RunSettings {
    pub history: bool,
    pub history_size: usize,
    pub autocomplete: bool,
}

impl Default for RunSettings {
    fn default() -> Self {
        Self {
            history: true,
            history_size: HISTORY_CAP as usize,
            autocomplete: true,
        }
    }
}

/// Build the canonical CLI `KeyTable` matching `nfua-run/hooks.py`.
pub fn key_table() -> KeyTable {
    let mut keys = KeyTable::new();
    keys.insert(
        "history",
        KeySpec::bool(
            true,
            "remember what was run (the drop-down list and inline completion)",
        ),
    );
    keys.insert(
        "history_size",
        KeySpec::int(HISTORY_CAP, 1, 100, "how many lines the history keeps"),
    );
    keys.insert(
        "autocomplete",
        KeySpec::bool(
            true,
            "complete the typed text inline (history, known names, paths)",
        ),
    );
    keys.insert(
        "clear_history",
        KeySpec::Action {
            help: "empty the history now (`--do clear_history`, also `--clear-history`)".into(),
        },
    );
    keys
}

/// Config directory: parent of `$NFUA_RUN_CONFIG` if set, else `~/.config/nfua/run`.
pub fn config_dir() -> PathBuf {
    if let Ok(over) = env::var("NFUA_RUN_CONFIG") {
        if !over.is_empty() {
            let p = PathBuf::from(&over);
            return p.parent().map(Path::to_path_buf).unwrap_or(p);
        }
    }
    paths::xdg_base(XdgKind::Config).join("nfua").join(ID)
}

pub fn config_file() -> PathBuf {
    if let Ok(over) = env::var("NFUA_RUN_CONFIG") {
        if !over.is_empty() {
            return PathBuf::from(over);
        }
    }
    config_dir().join("config.json")
}

pub fn history_file() -> PathBuf {
    config_dir().join("history.json")
}

pub fn cache_dir() -> PathBuf {
    paths::xdg_base(XdgKind::Cache).join("nfua").join(ID)
}

pub fn frame_cache_file() -> PathBuf {
    cache_dir().join("frame.json")
}

pub fn position_cache_file() -> PathBuf {
    cache_dir().join("position.json")
}

pub fn socket_path() -> PathBuf {
    ipc::socket_path(APP, false)
}

/// Read effective settings from `config.json`.
pub fn load_settings() -> RunSettings {
    let raw = config::read(&config_file());
    settings_from_map(&raw)
}

pub fn settings_from_map(raw: &Map<String, Value>) -> RunSettings {
    let keys = key_table();
    let eff = keys.effective(raw);
    RunSettings {
        history: eff
            .get("history")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        history_size: eff
            .get("history_size")
            .and_then(Value::as_i64)
            .unwrap_or(HISTORY_CAP)
            .clamp(1, 100) as usize,
        autocomplete: eff
            .get("autocomplete")
            .and_then(Value::as_bool)
            .unwrap_or(true),
    }
}

/// Write a single setting key to `config.json`, trimming history if `history_size` shrank.
pub fn write_setting(key: &str, value: Value) -> Result<(), String> {
    let mut patch = Map::new();
    patch.insert(key.to_string(), value.clone());
    config::merge_write(&config_file(), &patch, &[], false)
        .map_err(|e| format!("write config: {e}"))?;
    if key == "history_size" {
        if let Some(cap) = value.as_i64() {
            let cap = cap.clamp(1, 100) as usize;
            let items = load_history();
            if items.len() > cap {
                let _ = save_history_items(&items[..cap]);
            }
        }
    }
    Ok(())
}

/// Read MRU history from `history.json` (`{"items": [...]}`; also tolerates raw array).
pub fn load_history() -> Vec<String> {
    let p = history_file();
    let Ok(raw) = fs::read_to_string(&p) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let arr = match val {
        Value::Object(ref map) => map.get("items").and_then(Value::as_array),
        Value::Array(ref arr) => Some(arr),
        _ => None,
    };
    let Some(items) = arr else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if let Some(s) = item.as_str() {
            if !s.trim().is_empty() && !s.contains('\n') && !out.iter().any(|x| x == s) {
                out.push(s.to_string());
            }
        }
    }
    out
}

pub fn save_history_items(items: &[String]) -> Result<(), String> {
    let mut patch = Map::new();
    patch.insert("items".into(), json!(items));
    config::merge_write(&history_file(), &patch, &[], true)
        .map(|_| ())
        .map_err(|e| format!("write history: {e}"))
}

/// Prepend `text` (deduplicated) and truncate to `history_size`. Respects `history=false`.
pub fn add_history(text: &str) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains('\n') {
        return load_history();
    }
    let s = load_settings();
    if !s.history {
        return load_history();
    }
    let mut items: Vec<String> = load_history()
        .into_iter()
        .filter(|x| x != trimmed)
        .collect();
    items.insert(0, trimmed.to_string());
    items.truncate(s.history_size);
    let _ = save_history_items(&items);
    items
}

pub fn clear_history() -> Result<(), String> {
    save_history_items(&[]).map_err(|e| format!("cannot clear the history: {e}"))
}

// ---------------------------------------------------------------------------
// Frame extents, saved window position & taskbar corner placement
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameExtents {
    pub left: i32,
    pub right: i32,
    pub top: i32,
    pub bottom: i32,
}

impl FrameExtents {
    pub fn default_for_scale(scale: f32) -> Self {
        let px = |v: i32| ((v as f32) * scale).round() as i32;
        Self {
            left: px(1),
            right: px(1),
            top: px(31),
            bottom: px(1),
        }
    }
}

pub fn load_frame_extents(scale: f32) -> FrameExtents {
    let def = FrameExtents::default_for_scale(scale);
    let map = config::read(&frame_cache_file());
    let top = map
        .get("top")
        .and_then(Value::as_i64)
        .map(|v| v as i32)
        .unwrap_or(def.top);
    let bottom = map
        .get("bottom")
        .and_then(Value::as_i64)
        .map(|v| v as i32)
        .unwrap_or(def.bottom);
    let side = map
        .get("side")
        .and_then(Value::as_i64)
        .map(|v| v as i32)
        .unwrap_or(def.left);
    FrameExtents {
        left: side.max(0),
        right: side.max(0),
        top: top.max(0),
        bottom: bottom.max(0),
    }
}

pub fn save_frame_extents(ext: FrameExtents) {
    let mut m = Map::new();
    m.insert("top".into(), json!(ext.top));
    m.insert("bottom".into(), json!(ext.bottom));
    m.insert("side".into(), json!(ext.left));
    let _ = config::merge_write(&frame_cache_file(), &m, &[], true);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavedPosition {
    pub x: i32,
    pub y: i32,
}

pub fn load_saved_position() -> Option<SavedPosition> {
    let map = config::read(&position_cache_file());
    let x = map.get("x").and_then(Value::as_i64)? as i32;
    let y = map.get("y").and_then(Value::as_i64)? as i32;
    Some(SavedPosition { x, y })
}

pub fn save_position(pos: SavedPosition) {
    let mut m = Map::new();
    m.insert("x".into(), json!(pos.x));
    m.insert("y".into(), json!(pos.y));
    let _ = config::merge_write(&position_cache_file(), &m, &[], true);
}

#[derive(Debug, Clone)]
pub struct TaskbarGeo {
    pub edge: String,
    pub workarea: Option<Rect>,
}

/// Read `~/.config/nfua/taskbar/geometry.json` (or `$NFUA_TASKBAR_GEOMETRY_FILE`).
pub fn read_taskbar_geometry() -> Option<TaskbarGeo> {
    let path = env::var_os("NFUA_TASKBAR_GEOMETRY_FILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            paths::xdg_base(XdgKind::Config)
                .join("nfua")
                .join("taskbar")
                .join("geometry.json")
        });
    let map = config::read(&path);
    if map.is_empty() {
        return None;
    }
    let edge = map
        .get("edge")
        .and_then(Value::as_str)
        .filter(|e| matches!(*e, "bottom" | "top" | "left" | "right"))
        .unwrap_or("bottom")
        .to_string();
    let workarea = map.get("workarea").and_then(Value::as_array).and_then(|arr| {
        if arr.len() != 4 {
            return None;
        }
        let x = arr[0].as_f64()?.round() as i32;
        let y = arr[1].as_f64()?.round() as i32;
        let w = arr[2].as_f64()?.round() as i32;
        let h = arr[3].as_f64()?.round() as i32;
        if w > 0 && h > 0 {
            Some(Rect {
                x,
                y,
                width: w,
                height: h,
            })
        } else {
            None
        }
    });
    Some(TaskbarGeo { edge, workarea })
}

/// Pure corner rule matching `app.py::box_corner()`:
/// bottom bar (or no taskbar file) -> bottom-left; top/left bar -> top-left; right bar -> top-right.
pub fn box_corner(
    geo: Option<&TaskbarGeo>,
    avail: Rect,
    frame_w: i32,
    frame_h: i32,
    margin: i32,
) -> (i32, i32) {
    let mut area = avail;
    let mut edge = "bottom";
    if let Some(g) = geo {
        edge = g.edge.as_str();
        if let Some(wa) = g.workarea {
            area = wa;
        }
    }
    match edge {
        "bottom" => (area.x + margin, area.y + area.height - margin - frame_h),
        "right" => (area.x + area.width - margin - frame_w, area.y + margin),
        _ => (area.x + margin, area.y + margin),
    }
}

/// Clamp a saved outer window position inside `workarea` so it never opens off-screen.
pub fn clamp_position(pos: SavedPosition, workarea: Rect, frame_w: i32, frame_h: i32) -> (i32, i32) {
    let max_x = (workarea.x + workarea.width - frame_w).max(workarea.x);
    let max_y = (workarea.y + workarea.height - frame_h).max(workarea.y);
    (
        pos.x.clamp(workarea.x, max_x),
        pos.y.clamp(workarea.y, max_y),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_box_corner_all_edges() {
        let avail = Rect {
            x: 0,
            y: 0,
            width: 3840,
            height: 2080,
        };
        let (x, y) = box_corner(None, avail, 798, 346, 24);
        assert_eq!((x, y), (24, 2080 - 24 - 346));

        let top = TaskbarGeo {
            edge: "top".into(),
            workarea: Some(Rect {
                x: 0,
                y: 80,
                width: 3840,
                height: 2080,
            }),
        };
        assert_eq!(box_corner(Some(&top), avail, 798, 346, 24), (24, 104));

        let right = TaskbarGeo {
            edge: "right".into(),
            workarea: Some(Rect {
                x: 0,
                y: 0,
                width: 3760,
                height: 2160,
            }),
        };
        assert_eq!(
            box_corner(Some(&right), avail, 798, 346, 24),
            (3760 - 24 - 798, 24)
        );
    }

    #[test]
    fn test_clamp_position() {
        let wa = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1040,
        };
        assert_eq!(
            clamp_position(SavedPosition { x: 5000, y: -20 }, wa, 400, 180),
            (1520, 0)
        );
        assert_eq!(
            clamp_position(SavedPosition { x: 200, y: 300 }, wa, 400, 180),
            (200, 300)
        );
    }
}
