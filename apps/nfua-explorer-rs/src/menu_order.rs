//! Context-menu customization (order & hidden items) 1:1 with Python `explorer_features.py`.
//!
//! Persists to `~/.config/nfua/explorer/config.json` (`menu_order`, `menu_hidden`) AND
//! mirrors to `~/.config/nfua/explorer/menu_order.json` so both Explorer configs and
//! standalone inspection tools stay seamlessly in sync.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use nfua_common_rs::config;
use nfua_common_rs::context_menu::MenuItem;
use nfua_common_rs::i18n::{self, MsgKey};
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

fn canonical_key_for_action_id(id: &str, raw_label: &str) -> Option<&'static str> {
    if id.starts_with("edit_menu:") {
        return Some(TOOL_EDIT);
    }
    if id.starts_with("arrange_menu:") {
        return Some(TOOL_ARRANGE);
    }
    match id {
        "refresh" => Some("Refresh"),
        "undo" => Some("Undo"),
        "redo" => Some("Redo"),
        "pin_current" | "pin_selected" | "pin_drive" => Some("Pin to Fast Access"),
        "unpin_current" | "unpin_selected" | "unpin_drive" => Some("Unpin from Fast Access"),
        "map_current_as_drive" | "map_selected_as_drive" => Some("Map as drive..."),
        "paste" | "paste_into" | "paste_drive" => Some("Paste"),
        "paste_shortcut" => Some("Paste shortcut"),
        "open_terminal" | "open_terminal_sel" | "open_drive_term" => Some("Open Terminal here"),
        "props" | "drive_props" => Some("Properties"),
        "clear_recent" => Some("Clear recent files"),
        "open" => Some("Open"),
        "open_drive" => {
            if raw_label == "Mount" || raw_label == i18n::tr("Mount") {
                Some("Mount")
            } else {
                Some("Open")
            }
        }
        "open_file_location" => Some("Open file location"),
        "open_new_tab" | "open_drive_tab" => Some("Open in new tab"),
        "open_new_window" | "open_drive_window" => Some("Open in new window"),
        "share_folder" => Some("Give access to / Share"),
        "edit_file" => {
            if raw_label == "Edit with Notepad" || raw_label == i18n::tr("Edit with Notepad") {
                Some("Edit with Notepad")
            } else {
                Some("Edit")
            }
        }
        "convert_image" => Some("Convert / Resize image..."),
        "set_wallpaper" => Some("Set as desktop background"),
        "quick_look" => Some("Quick Look"),
        "allow_run" => Some("Allow & Run AppImage"),
        "resolve_convert" => Some("Convert for DaVinci Resolve..."),
        "play_media_playlist" => Some("Play media playlist"),
        "extract_all" => Some("Extract All..."),
        "extract_here" => Some("Extract here"),
        "extract_to" => Some("Extract to..."),
        "open_with_archive" => Some("Open with NFUA Archive"),
        "tzst_sel" => Some("Compress to tar.zst"),
        "compress_dlg" => Some("Compress..."),
        "extract_folder" => {
            if raw_label.contains('"') {
                Some("Extract to")
            } else {
                Some("Extract each to its own folder")
            }
        }
        "iso_mount" => Some("Mount"),
        "iso_unmount" => Some("Unmount"),
        "iso_write_usb" => Some("Write to USB..."),
        "cut" => Some("Cut"),
        "copy" => Some("Copy"),
        "duplicate" => Some("Duplicate"),
        "create_link_in" => Some("Create link in..."),
        "create_shortcut" => Some("Create shortcut"),
        "trash" => Some("Delete"),
        "rename" => {
            if raw_label == "Batch rename..." || raw_label == i18n::tr("Batch rename...") {
                Some("Batch rename...")
            } else {
                Some("Rename")
            }
        }
        "copy_path" | "copy_drive_path" => Some("Copy as path"),
        "unlock_drive" => Some("Unlock Drive..."),
        "disconnect_drive" => Some("Disconnect"),
        "eject_drive" => Some("Eject"),
        "change_drive_letter" => Some("Change drive letter..."),
        "open_diskmgmt" => Some("Open in Disk Management"),
        "disk_cleanup" => Some("Disk Cleanup"),
        "format_drive" => Some("Format..."),
        "wipe_drive" => Some("Clean and Format..."),
        _ => None,
    }
}

fn canonical_key_for_submenu(raw_label: &str) -> Option<&'static str> {
    if raw_label == i18n::t(MsgKey::View) {
        return Some("View");
    }
    if raw_label == i18n::t(MsgKey::SortBy) {
        return Some("Sort by");
    }
    if raw_label == i18n::t(MsgKey::OpenWith) {
        return Some("Open with");
    }
    const SUBMENU_KEYS: &[&str] = &[
        "View",
        "Sort by",
        "New",
        "Open with",
        "Actions",
        "Send to",
        "Rating",
        "Copy to",
        "Move to",
    ];
    SUBMENU_KEYS
        .iter()
        .copied()
        .find(|&canon| raw_label == canon || i18n::tr(canon) == raw_label)
}

/// Stable key for a menu entry whose label may vary dynamically or be localized
/// (`"Undo Delete"` -> `"Undo"`, `"Extract to \"foo/\""` -> `"Extract to"`, `"Rename..."` -> `"Rename"`).
pub fn menu_item_key(item: &MenuItem) -> Option<String> {
    let raw = match item {
        MenuItem::Separator => return None,
        MenuItem::Action { id, label, .. } => {
            let trimmed = label.trim();
            if let Some(canon) = canonical_key_for_action_id(id.as_str(), trimmed) {
                return Some(canon.to_string());
            }
            trimmed
        }
        MenuItem::Submenu { label, .. } => {
            let trimmed = label.trim();
            if let Some(canon) = canonical_key_for_submenu(trimmed) {
                return Some(canon.to_string());
            }
            trimmed
        }
    };
    let undo_tr = i18n::tr("Undo");
    if raw.starts_with("Undo ")
        || raw == "Undo"
        || raw.starts_with(&format!("{undo_tr} "))
        || raw == undo_tr
    {
        return Some("Undo".to_string());
    }
    let redo_tr = i18n::tr("Redo");
    if raw.starts_with("Redo ")
        || raw == "Redo"
        || raw.starts_with(&format!("{redo_tr} "))
        || raw == redo_tr
    {
        return Some("Redo".to_string());
    }
    if let Some((prefix, _)) = raw.split_once('"') {
        let p = prefix.trim();
        if !p.is_empty() {
            return Some(p.to_string());
        }
    }
    if raw == "Rename..." || raw == i18n::tr("Rename...") {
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
    // Map localized labels back to their canonical default keys so legacy or cross-locale
    // configs never produce duplicate rows in the arranger list.
    let mut tr_to_canon: HashMap<String, String> = HashMap::with_capacity(defaults.len());
    for d in defaults {
        if d != MENU_SEP {
            let tr_d = i18n::tr_dyn(d).into_owned();
            tr_to_canon.entry(tr_d).or_insert_with(|| d.clone());
        }
    }
    let mut out: Vec<String> = Vec::with_capacity(saved.len().max(defaults.len()));
    let mut have: HashSet<String> = HashSet::new();
    for k in saved {
        if k == MENU_SEP {
            continue;
        }
        let canon = tr_to_canon.get(k).cloned().unwrap_or_else(|| k.clone());
        if have.insert(canon.clone()) {
            out.push(canon);
        }
    }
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
/// - Preserves natural group separators when `order` has no explicit `MENU_SEP` entries,
///   while still honoring explicit `MENU_SEP` entries when present.
/// - Collapses consecutive, leading, and trailing separators automatically.
pub fn apply_menu_order(
    items: Vec<MenuItem>,
    order: &[String],
    hidden: &[String],
    show_tools: bool,
) -> Vec<MenuItem> {
    let mut hidden_set: HashSet<String> = HashSet::with_capacity(hidden.len() * 2);
    for h in hidden {
        hidden_set.insert(h.clone());
        hidden_set.insert(i18n::tr_dyn(h).into_owned());
    }
    let is_hidden = |k: &str| {
        hidden_set.contains(k) || hidden_set.contains(i18n::tr_dyn(k).as_ref())
    };
    let tool_edit_tr = i18n::tr(TOOL_EDIT);
    let tool_arrange_tr = i18n::tr(TOOL_ARRANGE);
    let is_tool = |k: &str, it: &MenuItem| {
        k == TOOL_EDIT
            || k == TOOL_ARRANGE
            || k == tool_edit_tr
            || k == tool_arrange_tr
            || matches!(
                it,
                MenuItem::Action { id, .. }
                    if id.starts_with("edit_menu:") || id.starts_with("arrange_menu:")
            )
    };
    let is_arrange_tool = |k: &str, it: &MenuItem| {
        k == TOOL_ARRANGE
            || k == tool_arrange_tr
            || matches!(
                it,
                MenuItem::Action { id, .. } if id.starts_with("arrange_menu:")
            )
    };

    let mut fallback_arrange: Option<MenuItem> = None;

    // 1. If no custom order, only filter hidden items and tidy separators
    if order.is_empty() {
        let mut filtered = Vec::with_capacity(items.len());
        for it in items {
            match &it {
                MenuItem::Separator => filtered.push(it),
                _ => {
                    if let Some(k) = menu_item_key(&it) {
                        if fallback_arrange.is_none() && is_arrange_tool(&k, &it) {
                            fallback_arrange = Some(it.clone());
                        }
                        if is_hidden(&k) && !(show_tools && is_tool(&k, &it)) {
                            continue;
                        }
                    }
                    filtered.push(it);
                }
            }
        }
        let mut out = collapse_separators(filtered);
        if out.is_empty() {
            if let Some(arr) = fallback_arrange {
                out.push(arr);
            }
        }
        return out;
    }

    // 2. Build rank map from custom order (supporting both canonical English and localized keys)
    let mut rank: HashMap<String, usize> = HashMap::new();
    let mut sep_positions: Vec<usize> = Vec::new();
    for (i, k) in order.iter().enumerate() {
        if k == MENU_SEP {
            sep_positions.push(i);
        } else {
            rank.entry(k.clone()).or_insert(i);
            let tr_k = i18n::tr_dyn(k).into_owned();
            rank.entry(tr_k).or_insert(i);
        }
    }

    // Track each item's original group so natural separators stay intact when `order`
    // has no explicit `MENU_SEP` markers.
    let mut placed: Vec<(f64, usize, usize, bool, MenuItem)> = Vec::new();
    let mut last_rank = -1.0_f64;
    let mut orig_group: usize = 0;
    let mut prev_was_sep = false;

    for (orig_idx, it) in items.into_iter().enumerate() {
        if matches!(it, MenuItem::Separator) {
            if !prev_was_sep {
                orig_group += 1;
            }
            prev_was_sep = true;
            continue;
        }
        let key = menu_item_key(&it).unwrap_or_default();
        if fallback_arrange.is_none() && is_arrange_tool(&key, &it) {
            fallback_arrange = Some(it.clone());
        }
        if is_hidden(&key) && !(show_tools && is_tool(&key, &it)) {
            continue;
        }
        let found_rank = rank
            .get(key.as_str())
            .copied()
            .or_else(|| rank.get(i18n::tr_dyn(&key).as_ref()).copied());
        let (r, line_before) = if let Some(ri) = found_rank {
            last_rank = ri as f64;
            (ri as f64, false)
        } else {
            let synth = last_rank + 0.0001 * ((orig_idx + 1) as f64);
            (synth, prev_was_sep)
        };
        placed.push((r, orig_idx, orig_group, line_before, it));
        prev_was_sep = false;
    }

    placed.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });

    let use_orig_groups = sep_positions.is_empty();
    let mut out: Vec<MenuItem> = Vec::with_capacity(placed.len() + sep_positions.len() + 8);
    let mut prev_rank: Option<f64> = None;
    let mut prev_group: Option<usize> = None;
    for (r, _, grp, line_before, it) in placed {
        if let Some(pr) = prev_rank {
            let need_sep = if use_orig_groups {
                line_before || prev_group.is_some_and(|pg| pg != grp)
            } else {
                line_before
                    || sep_positions
                        .iter()
                        .any(|&s| (s as f64) > pr && (s as f64) < r)
            };
            if need_sep {
                out.push(MenuItem::Separator);
            }
        }
        out.push(it);
        prev_rank = Some(r);
        prev_group = Some(grp);
    }

    let mut out = collapse_separators(out);
    if out.is_empty() {
        if let Some(arr) = fallback_arrange {
            out.push(arr);
        }
    }
    out
}

fn collapse_separators(items: Vec<MenuItem>) -> Vec<MenuItem> {
    let mut out = Vec::with_capacity(items.len());
    for it in items {
        if matches!(it, MenuItem::Separator)
            && (out.is_empty() || matches!(out.last(), Some(MenuItem::Separator)))
        {
            continue;
        }
        out.push(it);
    }
    while matches!(out.last(), Some(MenuItem::Separator)) {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_explorer_bg_menu() -> Vec<MenuItem> {
        vec![
            MenuItem::submenu(i18n::t(MsgKey::View), vec![]),
            MenuItem::submenu(i18n::t(MsgKey::SortBy), vec![]),
            MenuItem::action("refresh", i18n::t(MsgKey::Refresh)),
            MenuItem::Separator,
            MenuItem::action("undo", i18n::tr("Undo")),
            MenuItem::action("redo", i18n::tr("Redo")),
            MenuItem::Separator,
            MenuItem::action("pin_current", i18n::tr("Pin to Fast Access")),
            MenuItem::action("map_current_as_drive", i18n::tr("Map as drive...")),
            MenuItem::Separator,
            MenuItem::action("paste", i18n::t(MsgKey::Paste)),
            MenuItem::action("paste_shortcut", i18n::tr("Paste shortcut")),
            MenuItem::action("open_terminal", i18n::tr("Open Terminal here")),
            MenuItem::Separator,
            MenuItem::submenu(i18n::tr("New"), vec![]),
            MenuItem::Separator,
            MenuItem::action("edit_menu:background", i18n::tr(TOOL_EDIT)),
            MenuItem::action("arrange_menu:background", i18n::tr(TOOL_ARRANGE)),
            MenuItem::Separator,
            MenuItem::action("props", i18n::t(MsgKey::Properties)),
        ]
    }

    fn menu_signature(items: &[MenuItem]) -> Vec<String> {
        items
            .iter()
            .map(|it| match it {
                MenuItem::Separator => MENU_SEP.to_string(),
                _ => menu_item_key(it).unwrap_or_default(),
            })
            .collect()
    }

    fn assert_clean_separators(items: &[MenuItem]) {
        assert!(!matches!(items.first(), Some(MenuItem::Separator)), "leading separator");
        assert!(!matches!(items.last(), Some(MenuItem::Separator)), "trailing separator");
        for pair in items.windows(2) {
            assert!(
                !(matches!(pair[0], MenuItem::Separator) && matches!(pair[1], MenuItem::Separator)),
                "consecutive separators"
            );
        }
    }

    #[test]
    fn test_explorer_reordering_preserves_natural_group_separators() {
        let raw = sample_explorer_bg_menu();
        let mut order = default_menu_keys(&raw);
        let idx = order.iter().position(|k| k == "Open Terminal here").unwrap();
        let moved = order.remove(idx);
        order.insert(0, moved);

        let arranged = apply_menu_order(raw, &order, &[], false);
        assert_clean_separators(&arranged);
        let sig = menu_signature(&arranged);
        assert_eq!(sig[0], "Open Terminal here");
        assert_eq!(sig[1], "---");
        assert_eq!(sig[2], "View");
        assert_eq!(sig[3], "Sort by");
        assert_eq!(sig[4], "Refresh");
        assert_eq!(sig[5], "---");
        assert_eq!(
            arranged.iter().filter(|m| matches!(m, MenuItem::Separator)).count(),
            7,
            "every natural group separator must survive reordering: {sig:?}"
        );
    }

    #[test]
    fn test_explorer_hiding_one_item_preserves_separators_even_with_flat_order() {
        let raw = sample_explorer_bg_menu();
        let defaults = default_menu_keys(&raw);

        let with_empty_order = apply_menu_order(raw.clone(), &[], &["Paste shortcut".into()], false);
        let with_flat_order = apply_menu_order(raw, &defaults, &["Paste shortcut".into()], false);
        assert_clean_separators(&with_empty_order);
        assert_clean_separators(&with_flat_order);
        assert_eq!(menu_signature(&with_flat_order), menu_signature(&with_empty_order));
        assert_eq!(
            with_flat_order.iter().filter(|m| matches!(m, MenuItem::Separator)).count(),
            6
        );
    }

    #[test]
    fn test_explorer_explicit_menu_sep_honored() {
        let raw = sample_explorer_bg_menu();
        let order = vec![
            "Properties".to_string(),
            "New".to_string(),
            MENU_SEP.to_string(),
            "Refresh".to_string(),
            "View".to_string(),
            "Sort by".to_string(),
            "Undo".to_string(),
            "Redo".to_string(),
            "Pin to Fast Access".to_string(),
            "Map as drive...".to_string(),
            "Paste".to_string(),
            "Paste shortcut".to_string(),
            "Open Terminal here".to_string(),
            TOOL_EDIT.to_string(),
            TOOL_ARRANGE.to_string(),
        ];
        let arranged = apply_menu_order(raw, &order, &[], false);
        assert_clean_separators(&arranged);
        let sig = menu_signature(&arranged);
        assert_eq!(&sig[..5], &["Properties", "New", "---", "Refresh", "View"]);
        assert_eq!(
            arranged.iter().filter(|m| matches!(m, MenuItem::Separator)).count(),
            1,
            "explicit MENU_SEP order must emit only its explicit separator(s): {sig:?}"
        );
    }

    #[test]
    fn test_explorer_reset_and_all_hidden_recovery() {
        let raw = sample_explorer_bg_menu();
        let all_keys = default_menu_keys(&raw);

        // Reset (empty order + empty hidden) restores exact default items + separators
        let restored = apply_menu_order(raw.clone(), &[], &[], false);
        assert_eq!(menu_signature(&restored), menu_signature(&raw));

        // Hiding every item: Shift+right-click shows both Edit & Arrange tools
        let shifted = apply_menu_order(raw.clone(), &all_keys, &all_keys, true);
        let sig_shifted = menu_signature(&shifted);
        assert!(sig_shifted.contains(&TOOL_ARRANGE.to_string()));
        assert!(sig_shifted.contains(&TOOL_EDIT.to_string()));

        // Normal right-click when literally every item is hidden still recovers Arrange tool
        let fallback = apply_menu_order(raw, &all_keys, &all_keys, false);
        assert_eq!(menu_signature(&fallback), vec![TOOL_ARRANGE]);
    }

    #[test]
    fn test_explorer_ukrainian_labels_canonicalize_and_preserve_separators() {
        let _lg = crate::test_locale_guard("uk");
        let raw_uk = sample_explorer_bg_menu();
        let defaults_uk = default_menu_keys(&raw_uk);
        for canon in [
            "View",
            "Sort by",
            "Refresh",
            "Paste",
            "Open Terminal here",
            "New",
            "Properties",
            TOOL_ARRANGE,
        ] {
            assert!(
                defaults_uk.iter().any(|k| k == canon),
                "expected canonical key '{canon}' in uk defaults: {defaults_uk:?}"
            );
        }

        // Move Properties to top and hide Paste shortcut under Ukrainian locale
        let mut order = defaults_uk.clone();
        let p_idx = order.iter().position(|k| k == "Properties").unwrap();
        let p = order.remove(p_idx);
        order.insert(0, p);

        let arranged_uk = apply_menu_order(raw_uk, &order, &["Paste shortcut".into()], false);
        assert_clean_separators(&arranged_uk);
        let sig = menu_signature(&arranged_uk);
        assert_eq!(sig[0], "Properties");
        assert_eq!(sig[1], "---");
        assert_eq!(sig[2], "View");
        assert!(!sig.iter().any(|k| k == "Paste shortcut"));
        assert_eq!(
            arranged_uk.iter().filter(|m| matches!(m, MenuItem::Separator)).count(),
            6
        );
    }
}
