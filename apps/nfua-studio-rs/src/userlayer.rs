//! User icon choices layer (`icons.json`) mirroring `nfua_studio/userlayer.py`.
//!
//! File format (`~/.config/nfua/shell/icons.json` or `$NFUA_ICONS_FILE`):
//! `{"format": 1, "slots": {"taskbar.start": {"source": "...", "tint": true}}}`

use nfua_common_rs::assets;
use nfua_common_rs::config;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const FORMAT: i64 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChoiceEntry {
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tint: Option<bool>,
}

impl ChoiceEntry {
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("source".into(), json!(self.source));
        if let Some(t) = self.tint {
            obj.insert("tint".into(), json!(t));
        }
        Value::Object(obj)
    }
}

pub fn user_file() -> PathBuf {
    assets::icons_file()
}

pub fn read_raw(path: &Path) -> (Map<String, Value>, Vec<String>) {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Map::new(), Vec::new()),
        Err(e) => {
            return (
                Map::new(),
                vec![format!("the icon choices file cannot be read ({e})")],
            )
        }
    };
    if text.trim().is_empty() {
        return (Map::new(), Vec::new());
    }
    let val: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            return (
                Map::new(),
                vec![format!("the icon choices file is not valid JSON ({e})")],
            )
        }
    };
    let Some(obj) = val.as_object() else {
        return (
            Map::new(),
            vec!["the icon choices file is not a JSON object".to_string()],
        );
    };
    let mut bad = Vec::new();
    let fmt = obj.get("format");
    if fmt.and_then(Value::as_i64) != Some(FORMAT) {
        bad.push(format!(
            "the icon choices file has format {:?} (this version reads {})",
            fmt, FORMAT
        ));
    }
    if let Some(slots) = obj.get("slots") {
        if !slots.is_object() {
            bad.push("\"slots\" in the icon choices file is not an object".to_string());
        }
    }
    if bad.is_empty() {
        (obj.clone(), bad)
    } else {
        (Map::new(), bad)
    }
}

fn clean_slots(slots_val: Option<&Value>) -> BTreeMap<String, ChoiceEntry> {
    let mut out = BTreeMap::new();
    let Some(obj) = slots_val.and_then(Value::as_object) else {
        return out;
    };
    for (sid, entry) in obj {
        if sid.is_empty() {
            continue;
        }
        let Some(eobj) = entry.as_object() else {
            continue;
        };
        let Some(src) = eobj
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let tint = eobj.get("tint").and_then(Value::as_bool);
        out.insert(
            sid.clone(),
            ChoiceEntry {
                source: src.to_string(),
                tint,
            },
        );
    }
    out
}

pub fn user_choices() -> BTreeMap<String, ChoiceEntry> {
    let p = user_file();
    let (data, bad) = read_raw(&p);
    if !bad.is_empty() {
        return BTreeMap::new();
    }
    clean_slots(data.get("slots"))
}

pub fn user_problems() -> Vec<String> {
    read_raw(&user_file()).1
}

pub fn check_entry(sid: &str, entry: Option<&ChoiceEntry>) -> Result<(), String> {
    if sid.is_empty() {
        return Err("a slot id must be text".to_string());
    }
    if let Some(e) = entry {
        if e.source.trim().is_empty() {
            return Err(format!("{sid}: a choice needs a \"source\""));
        }
    }
    Ok(())
}

/// Atomic merge of `{slot: Some(entry) | None}` into `icons.json`.
/// Preserves unknown top-level and per-slot fields; refuses to overwrite a corrupt file.
pub fn write_user_choices(
    changes: &BTreeMap<String, Option<ChoiceEntry>>,
) -> Result<BTreeMap<String, ChoiceEntry>, String> {
    for (sid, e) in changes {
        check_entry(sid, e.as_ref())?;
    }
    let p = user_file();
    let (mut data, bad) = read_raw(&p);
    if !bad.is_empty() {
        return Err(bad.join("; "));
    }
    data.insert("format".into(), json!(FORMAT));
    let mut slots_map = data
        .get("slots")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    for (sid, entry_opt) in changes {
        match entry_opt {
            None => {
                slots_map.remove(sid);
            }
            Some(e) => {
                let mut merged = slots_map
                    .get(sid)
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                merged.remove("source");
                merged.remove("tint");
                merged.insert("source".into(), json!(e.source));
                if let Some(t) = e.tint {
                    merged.insert("tint".into(), json!(t));
                }
                slots_map.insert(sid.clone(), Value::Object(merged));
            }
        }
    }

    // Keep sorted keys deterministically
    let sorted: BTreeMap<String, Value> = slots_map.into_iter().collect();
    let mut sorted_map = Map::new();
    for (k, v) in sorted {
        sorted_map.insert(k, v);
    }
    data.insert("slots".into(), Value::Object(sorted_map));

    let text = serde_json::to_string_pretty(&Value::Object(data))
        .map_err(|e| format!("json error: {e}"))?
        + "\n";
    config::atomic_write_text(&p, &text).map_err(|e| e.to_string())?;
    Ok(user_choices())
}

/// Resolve candidate filesystem paths for a saved `source` text (absolute or relative to source roots).
pub fn source_candidates(source: &str) -> Vec<PathBuf> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let p = if let Some(rest) = trimmed.strip_prefix("~/") {
        nfua_common_rs::paths::home_dir().join(rest)
    } else {
        PathBuf::from(trimmed)
    };
    if p.is_absolute() {
        return vec![p];
    }
    assets::source_roots()
        .into_iter()
        .map(|root| root.join(&p))
        .collect()
}

/// Find the best matching SVG or PNG picture in `source_path` for target pixel `size` and `tint`.
pub fn find_in_source(source_path: &Path, size: u32, tint: bool) -> Option<PathBuf> {
    if source_path.is_file() {
        let ext = source_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "svg" || ext == "png" {
            return Some(source_path.to_path_buf());
        }
        return None;
    }
    let folder = source_path.parent()?;
    let name = source_path.file_name()?.to_str()?;
    if name.is_empty() || !folder.is_dir() {
        return None;
    }

    // 1. Prefer tintable SVG when tinting, or regular SVG
    let svg_order: &[&str] = if tint {
        &["svg-tintable", "svg"]
    } else {
        &["svg", "svg-tintable"]
    };
    for sub in svg_order {
        let p = folder.join(sub).join(format!("{name}.svg"));
        if p.is_file() {
            return Some(p);
        }
    }
    let plain_svg = folder.join(format!("{name}.svg"));
    if plain_svg.is_file() {
        return Some(plain_svg);
    }

    // 2. Fallback to PNG matching closest size >= requested (or largest available)
    if let Some(p) = assets::find_png_in_source(source_path, size) {
        return Some(p);
    }

    // 3. Check concept-set PNG subfolders (png-full, png-256, png-32)
    let mut sized: Vec<(u32, PathBuf)> = Vec::new();
    let mut unsized_pngs: Vec<PathBuf> = Vec::new();
    for sub in ["png-full", "png-256", "png-32", ""] {
        let dir = if sub.is_empty() {
            folder.to_path_buf()
        } else {
            folder.join(sub)
        };
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for ent in entries.flatten() {
            let path = ent.path();
            if !path.is_file() {
                continue;
            }
            let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some(stem) = fname
                .strip_suffix(".png")
                .or_else(|| fname.strip_suffix(".PNG"))
            else {
                continue;
            };
            if stem == name {
                unsized_pngs.push(path);
            } else if let Some(rest) = stem
                .strip_prefix(name)
                .and_then(|r| r.strip_prefix('_').or_else(|| r.strip_prefix('-')))
            {
                if let Ok(z) = rest.parse::<u32>() {
                    sized.push((z, path));
                }
            }
        }
    }
    sized.sort_by_key(|(z, _)| *z);
    if let Some((_, p)) = sized.iter().find(|(z, _)| *z >= size) {
        return Some(p.clone());
    }
    if let Some((_, p)) = sized.last() {
        return Some(p.clone());
    }
    unsized_pngs.into_iter().next()
}
