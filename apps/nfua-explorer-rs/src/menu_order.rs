//! Context-menu customization (order & hidden items) 1:1 with Python `explorer_features.py`.
//!
//! Persists to `~/.config/nfua/explorer/config.json` (`menu_order`, `menu_hidden`) AND
//! mirrors to `~/.config/nfua/explorer/menu_order.json` so both Explorer configs and
//! standalone inspection tools stay seamlessly in sync.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use nfua_common_rs::config;
use nfua_common_rs::context_menu::MenuItem;
use serde_json::{Map, Value};

pub const MENU_SEP: &str = "---";
pub const TOOL_EDIT: &str = "Edit this menu";
pub const TOOL_ARRANGE: &str = "Arrange this menu...";

#[derive(Debug, Clone, Default)]
pub struct MenuCustomization {
    pub order: HashMap<String, Vec<String>>,
    pub hidden: HashMap<String, Vec<String>>,
}

impl MenuCustomization {
    pub fn load_from(config_file: &Path) -> Self {
        let mut out = Self::default();
        // 1. Load from config.json (`menu_order`, `menu_hidden`)
        let map = config::read(config_file);
        out.merge_from_map(&map);
        // 2. Also load from sibling `menu_order.json` if present (takes precedence when newer/present)
        if let Some(dir) = config_file.parent() {
            let sidecar = dir.join("menu_order.json");
            if sidecar.is_file() {
                let smap = config::read(&sidecar);
                out.merge_from_map(&smap);
            }
        }
        out
    }

    fn merge_from_map(&mut self, map: &Map<String, Value>) {
        if let Some(obj) = map.get("menu_order").and_then(Value::as_object) {
            for (k, v) in obj {
                if let Some(arr) = v.as_array() {
                    let list: Vec<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    if !list.is_empty() {
                        self.order.insert(k.clone(), list);
                    }
                }
            }
        }
        if let Some(obj) = map.get("menu_hidden").and_then(Value::as_object) {
            for (k, v) in obj {
                if let Some(arr) = v.as_array() {
                    let list: Vec<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    self.hidden.insert(k.clone(), list);
                }
            }
        }
    }

    pub fn save_to(&self, config_file: &Path) -> Result<(), String> {
        let mut order_obj = Map::new();
        for (k, v) in &self.order {
            if !v.is_empty() {
                order_obj.insert(
                    k.clone(),
                    Value::Array(v.iter().cloned().map(Value::String).collect()),
                );
            }
        }
        let mut hidden_obj = Map::new();
        for (k, v) in &self.hidden {
            if !v.is_empty() {
                hidden_obj.insert(
                    k.clone(),
                    Value::Array(v.iter().cloned().map(Value::String).collect()),
                );
            }
        }

        let mut ch = Map::new();
        ch.insert("menu_order".into(), Value::Object(order_obj.clone()));
        ch.insert("menu_hidden".into(), Value::Object(hidden_obj.clone()));
        config::merge_write(config_file, &ch, &[], true).map_err(|e| e.to_string())?;

        if let Some(dir) = config_file.parent() {
            let sidecar: PathBuf = dir.join("menu_order.json");
            let mut root = Map::new();
            root.insert("menu_order".into(), Value::Object(order_obj));
            root.insert("menu_hidden".into(), Value::Object(hidden_obj));
            let _ = config::merge_write(&sidecar, &root, &[], true);
        }
        Ok(())
    }

    pub fn order_for(&self, kind: &str) -> &[String] {
        self.order.get(kind).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn hidden_for(&self, kind: &str) -> &[String] {
        self.hidden.get(kind).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn set_surface(&mut self, kind: &str, order: Vec<String>, hidden: Vec<String>) {
        if order.is_empty() {
            self.order.remove(kind);
        } else {
            self.order.insert(kind.to_string(), order);
        }
        if hidden.is_empty() {
            self.hidden.remove(kind);
        } else {
            self.hidden.insert(kind.to_string(), hidden);
        }
    }
}

/// Stable key for a menu entry whose label may vary dynamically
/// (`"Undo Delete"` -> `"Undo"`, `"Extract to \"foo/\""` -> `"Extract to"`, `"Rename..."` -> `"Rename"`).
pub fn menu_item_key(item: &MenuItem) -> Option<String> {
    let raw = match item {
        MenuItem::Separator => return None,
        MenuItem::Action { label, .. } | MenuItem::Submenu { label, .. } => label.trim(),
    };
    if raw.starts_with("Undo ") || raw == "Undo" {
        return Some("Undo".to_string());
    }
    if raw.starts_with("Redo ") || raw == "Redo" {
        return Some("Redo".to_string());
    }
    if let Some((prefix, _)) = raw.split_once('"') {
        let p = prefix.trim();
        if !p.is_empty() {
            return Some(p.to_string());
        }
    }
    if raw == "Rename..." {
        return Some("Rename".to_string());
    }
    Some(raw.to_string())
}

/// Extract ordered non-separator keys from a built menu (deduplicated, preserving first occurrence).
pub fn default_menu_keys(items: &[MenuItem]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for it in items {
        if let Some(k) = menu_item_key(it) {
            if seen.insert(k.clone()) {
                out.push(k);
            }
        }
    }
    out
}

/// Merge saved order with current default keys so newly added menu items appear cleanly.
pub fn merge_order_keys(saved: &[String], defaults: &[String]) -> Vec<String> {
    if saved.is_empty() {
        return defaults.to_vec();
    }
    let mut out: Vec<String> = saved
        .iter()
        .filter(|k| k.as_str() != MENU_SEP)
        .cloned()
        .collect();
    let mut have: HashSet<String> = out.iter().cloned().collect();
    let mut prev: Option<String> = None;
    for k in defaults {
        if k == MENU_SEP {
            continue;
        }
        if !have.contains(k) {
            let pos = prev
                .as_ref()
                .and_then(|pk| out.iter().position(|x| x == pk))
                .map(|i| i + 1)
                .unwrap_or(out.len());
            out.insert(pos, k.clone());
            have.insert(k.clone());
        }
        prev = Some(k.clone());
    }
    out
}

/// Apply saved custom order and hidden filters to a built `Vec<MenuItem>`.
///
/// - When `show_tools == true` (e.g. Shift+right-click), `"Edit this menu"` and
///   `"Arrange this menu..."` are never hidden so the user can always recover.
/// - Collapses consecutive, leading, and trailing separators automatically.
pub fn apply_menu_order(
    items: Vec<MenuItem>,
    order: &[String],
    hidden: &[String],
    show_tools: bool,
) -> Vec<MenuItem> {
    let hidden_set: HashSet<&str> = hidden.iter().map(String::as_str).collect();
    let is_tool = |k: &str| k == TOOL_EDIT || k == TOOL_ARRANGE;

    // 1. If no custom order, only filter hidden items and tidy separators
    if order.is_empty() {
        let mut filtered = Vec::with_capacity(items.len());
        for it in items {
            match &it {
                MenuItem::Separator => filtered.push(it),
                _ => {
                    if let Some(k) = menu_item_key(&it) {
                        if hidden_set.contains(k.as_str()) && !(show_tools && is_tool(&k)) {
                            continue;
                        }
                    }
                    filtered.push(it);
                }
            }
        }
        return collapse_separators(filtered);
    }

    // 2. Build rank map from custom order
    let mut rank: HashMap<&str, usize> = HashMap::new();
    let mut sep_positions: Vec<usize> = Vec::new();
    for (i, k) in order.iter().enumerate() {
        if k == MENU_SEP {
            sep_positions.push(i);
        } else {
            rank.entry(k.as_str()).or_insert(i);
        }
    }

    // Record whether each original item had a separator immediately before it
    let mut placed: Vec<(f64, usize, bool, MenuItem)> = Vec::new();
    let mut last_rank = -1.0_f64;
    let mut prev_was_sep = false;

    for (orig_idx, it) in items.into_iter().enumerate() {
        if matches!(it, MenuItem::Separator) {
            prev_was_sep = true;
            continue;
        }
        let key = menu_item_key(&it).unwrap_or_default();
        if hidden_set.contains(key.as_str()) && !(show_tools && is_tool(&key)) {
            prev_was_sep = false;
            continue;
        }
        let (r, line_before) = if let Some(&ri) = rank.get(key.as_str()) {
            last_rank = ri as f64;
            (ri as f64, false)
        } else {
            let synth = last_rank + 0.0001 * ((orig_idx + 1) as f64);
            (synth, prev_was_sep)
        };
        placed.push((r, orig_idx, line_before, it));
        prev_was_sep = false;
    }

    placed.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });

    let mut out: Vec<MenuItem> = Vec::with_capacity(placed.len() + sep_positions.len());
    let mut prev_rank: Option<f64> = None;
    for (r, _, line_before, it) in placed {
        if let Some(pr) = prev_rank {
            let need_sep = line_before
                || sep_positions
                    .iter()
                    .any(|&s| (s as f64) > pr && (s as f64) < r);
            if need_sep {
                out.push(MenuItem::Separator);
            }
        }
        out.push(it);
        prev_rank = Some(r);
    }

    collapse_separators(out)
}

fn collapse_separators(items: Vec<MenuItem>) -> Vec<MenuItem> {
    let mut out = Vec::with_capacity(items.len());
    for it in items {
        if matches!(it, MenuItem::Separator) {
            if out.is_empty() || matches!(out.last(), Some(MenuItem::Separator)) {
                continue;
            }
        }
        out.push(it);
    }
    while matches!(out.last(), Some(MenuItem::Separator)) {
        out.pop();
    }
    out
}
