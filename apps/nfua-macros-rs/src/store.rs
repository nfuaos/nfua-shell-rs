//! Atomic JSON config store, settings hooks, and validated import/export.
//!
//! 1:1 parity with `nfua_macros/store.py`.

use crate::gate;
use crate::model::{self, Rule, RulesDocument, SCHEMA_VERSION};
use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub const ENV_CONFIG: &str = "NFUA_MACROS_CONFIG";
pub const ENV_SETTINGS: &str = "NFUA_MACROS_SETTINGS";

/// Effective settings struct matching `SETTINGS_KEYS`.
#[derive(Debug, Clone)]
pub struct Settings {
    pub theme: String,
    pub pause_on_fullscreen: bool,
    pub pause_on_gamemode: bool,
    pub paste_restore_clipboard: bool,
    pub rules_file: String,
}

impl Settings {
    pub fn to_json_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("theme".into(), json!(self.theme));
        m.insert("pause_on_fullscreen".into(), json!(self.pause_on_fullscreen));
        m.insert("pause_on_gamemode".into(), json!(self.pause_on_gamemode));
        m.insert(
            "paste_restore_clipboard".into(),
            json!(self.paste_restore_clipboard),
        );
        m.insert("rules_file".into(), json!(self.rules_file));
        m
    }
}

/// Standard `KeyTable` for `--keys`, `--get`, `--set`, `--do`.
pub fn settings_key_table(include_actions: bool) -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "dark", "light"],
            i18n::tr("window theme (follow/dark/light)"),
        ),
    );
    t.insert(
        "pause_on_fullscreen",
        KeySpec::bool(
            true,
            i18n::tr("auto-pause snippets and macros over fullscreen windows"),
        ),
    );
    t.insert(
        "pause_on_gamemode",
        KeySpec::bool(true, i18n::tr("auto-pause while NFUA Game Mode is active")),
    );
    t.insert(
        "paste_restore_clipboard",
        KeySpec::bool(
            true,
            i18n::tr("restore previous clipboard text after paste expansion"),
        ),
    );
    t.insert(
        "rules_file",
        KeySpec::ReadOnly {
            default: json!("~/.config/nfua/macros/rules.json"),
            why: i18n::tr("rules file path is fixed").into(),
            help: i18n::tr("rules storage file").into(),
        },
    );
    if include_actions {
        t.insert(
            "reload",
            KeySpec::Action {
                help: i18n::tr("ask running daemon to reload rules.json").into(),
            },
        );
        t.insert(
            "stop_daemon",
            KeySpec::Action {
                help: i18n::tr("ask running daemon to stop cleanly").into(),
            },
        );
    }
    t
}

fn env_var(env_map: Option<&HashMap<String, String>>, key: &str) -> Option<String> {
    match env_map {
        Some(m) => m.get(key).cloned().filter(|s| !s.trim().is_empty()),
        None => env::var(key).ok().filter(|s| !s.trim().is_empty()),
    }
}

fn absolutize(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(p)
    }
}

pub fn config_folder(env_map: Option<&HashMap<String, String>>) -> PathBuf {
    if let Some(over) = env_var(env_map, ENV_CONFIG) {
        let abs = absolutize(Path::new(over.trim()));
        return abs.parent().unwrap_or_else(|| Path::new("/")).to_path_buf();
    }
    if let Some(m) = env_map {
        let base = m
            .get("XDG_CONFIG_HOME")
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                m.get("HOME")
                    .filter(|s| !s.trim().is_empty())
                    .map(|h| PathBuf::from(h).join(".config"))
                    .unwrap_or_else(|| paths::xdg_base(XdgKind::Config))
            });
        return base.join(paths::ROOT).join(model::CONFIG_APP);
    }
    paths::app_dir(XdgKind::Config, model::CONFIG_APP)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join("macros"))
}

pub fn rules_path(env_map: Option<&HashMap<String, String>>) -> PathBuf {
    if let Some(over) = env_var(env_map, ENV_CONFIG) {
        return absolutize(Path::new(over.trim()));
    }
    config_folder(env_map).join("rules.json")
}

pub fn settings_path(env_map: Option<&HashMap<String, String>>) -> PathBuf {
    if let Some(over) = env_var(env_map, ENV_SETTINGS) {
        return absolutize(Path::new(over.trim()));
    }
    config_folder(env_map).join("settings.json")
}

pub fn load_settings(env_map: Option<&HashMap<String, String>>) -> Settings {
    let p = settings_path(env_map);
    let raw = config::read(&p);
    let table = settings_key_table(false);
    let eff = table.effective(&raw);
    let theme = eff
        .get("theme")
        .and_then(Value::as_str)
        .unwrap_or("follow")
        .to_string();
    let pause_on_fullscreen = eff
        .get("pause_on_fullscreen")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let pause_on_gamemode = eff
        .get("pause_on_gamemode")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let paste_restore_clipboard = eff
        .get("paste_restore_clipboard")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    Settings {
        theme,
        pause_on_fullscreen,
        pause_on_gamemode,
        paste_restore_clipboard,
        rules_file: rules_path(env_map).to_string_lossy().into_owned(),
    }
}

#[derive(Debug, Clone)]
pub enum StoreError {
    Permission(String),
    Corrupt(String),
    Validation(String),
    Io(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Permission(s) | Self::Corrupt(s) | Self::Validation(s) | Self::Io(s) => {
                f.write_str(s)
            }
        }
    }
}

impl std::error::Error for StoreError {}

/// Validate and atomically save one setting key (gated).
pub fn save_setting(
    key: &str,
    raw_value: &Value,
    env_map: Option<&HashMap<String, String>>,
) -> Result<Value, StoreError> {
    gate::require_write(env_map, false).map_err(StoreError::Permission)?;
    let table = settings_key_table(false);
    let typed = table
        .parse(key, raw_value)
        .map_err(StoreError::Validation)?;
    let p = settings_path(env_map);
    let mut updates = Map::new();
    updates.insert(key.to_string(), typed.clone());
    config::merge_write(&p, &updates, &[], true).map_err(StoreError::Io)?;
    Ok(typed)
}

/// Load and validate `rules.json`.
///
/// Missing file returns `(empty_document(), None)`. Corrupt JSON or invalid schema returns
/// `(empty_document(), Some(reason))` and leaves the corrupt file untouched on disk.
pub fn load_rules_checked(
    path: Option<&Path>,
    env_map: Option<&HashMap<String, String>>,
) -> (RulesDocument, Option<String>) {
    let owned;
    let p = match path {
        Some(p) => p,
        None => {
            owned = rules_path(env_map);
            &owned
        }
    };
    let raw_text = match fs::read_to_string(p) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (model::empty_document(), None),
        Err(e) => {
            return (
                model::empty_document(),
                Some(format!("{}: {e}", p.display())),
            );
        }
    };
    let parsed: Value = match serde_json::from_str(&raw_text) {
        Ok(v) => v,
        Err(e) => {
            return (
                model::empty_document(),
                Some(format!("corrupt JSON in {}: {e}", p.display())),
            );
        }
    };
    match model::normalize_document_value(&parsed) {
        Ok(doc) => (doc, None),
        Err(e) => (
            model::empty_document(),
            Some(format!("invalid rules schema in {}: {e}", p.display())),
        ),
    }
}

pub fn load_rules(
    path: Option<&Path>,
    env_map: Option<&HashMap<String, String>>,
) -> Vec<Rule> {
    load_rules_checked(path, env_map).0.rules
}

fn backup_corrupt(path: &Path) {
    let stamp = local_timestamp_compact();
    let bak = PathBuf::from(format!("{}.broken-{stamp}", path.display()));
    let _ = fs::rename(path, bak);
}

fn local_timestamp_compact() -> String {
    // SAFETY: POSIX `time` + `localtime_r` on valid stack structs.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

/// Validate and atomically write Schema v1 `rules` to `rules.json` (gated).
pub fn save_rules(
    rules: &[Rule],
    path: Option<&Path>,
    env_map: Option<&HashMap<String, String>>,
    force_over_corrupt: bool,
) -> Result<RulesDocument, StoreError> {
    gate::require_write(env_map, false).map_err(StoreError::Permission)?;
    let clean = model::normalize_rules(rules).map_err(|e| StoreError::Validation(e.0))?;
    let owned;
    let p = match path {
        Some(p) => p,
        None => {
            owned = rules_path(env_map);
            &owned
        }
    };
    if p.exists() {
        let (_existing, err) = load_rules_checked(Some(p), env_map);
        if let Some(reason) = err {
            if !force_over_corrupt {
                return Err(StoreError::Corrupt(reason));
            }
            backup_corrupt(p);
        }
    }
    let mut text = serde_json::to_string_pretty(&clean)
        .map_err(|e| StoreError::Io(e.to_string()))?;
    text.push('\n');
    config::atomic_write_text(p, &text).map_err(|e| StoreError::Io(e.to_string()))?;
    Ok(clean)
}

/// Persist the updated rotating-phrase index for `rule_id` atomically.
pub fn update_rotate_index(
    rule_id: &str,
    new_index: usize,
    path: Option<&Path>,
    env_map: Option<&HashMap<String, String>>,
) -> Result<bool, StoreError> {
    gate::require_write(env_map, false).map_err(StoreError::Permission)?;
    let owned;
    let p = match path {
        Some(p) => p,
        None => {
            owned = rules_path(env_map);
            &owned
        }
    };
    let (mut doc, err) = load_rules_checked(Some(p), env_map);
    if err.is_some() {
        return Ok(false);
    }
    let mut changed = false;
    for r in &mut doc.rules {
        if let Rule::Snippet(s) = r {
            if s.id == rule_id && !s.phrases.is_empty() {
                let idx = new_index % s.phrases.len();
                if s.rotate_index != idx {
                    s.rotate_index = idx;
                    changed = true;
                }
                break;
            }
        }
    }
    if changed {
        let mut text = serde_json::to_string_pretty(&doc)
            .map_err(|e| StoreError::Io(e.to_string()))?;
        text.push('\n');
        config::atomic_write_text(p, &text).map_err(|e| StoreError::Io(e.to_string()))?;
    }
    Ok(changed)
}

/// Validate and write rules bundle to `file_path`.
pub fn export_bundle(rules: &[Rule], file_path: &Path) -> Result<Value, StoreError> {
    let doc = model::normalize_rules(rules).map_err(|e| StoreError::Validation(e.0))?;
    let bundle = json!({
        "version": SCHEMA_VERSION,
        "app": model::APP,
        "rules": doc.rules,
    });
    let mut text = serde_json::to_string_pretty(&bundle)
        .map_err(|e| StoreError::Io(e.to_string()))?;
    text.push('\n');
    config::atomic_write_text(file_path, &text).map_err(|e| StoreError::Io(e.to_string()))?;
    Ok(bundle)
}

/// Largest rules bundle `--import` / Import… will read (a real bundle is a few KiB).
pub const MAX_IMPORT_BYTES: u64 = 8 * 1024 * 1024;

/// Expand a leading `~` / `~/` in a path typed by the user (the GUI prompt and CLI arguments
/// are not shell-expanded, so `~/rules.json` used to create a literal `~` folder).
pub fn expand_user_path(raw: &str) -> PathBuf {
    let t = raw.trim();
    if t == "~" {
        return nfua_common_rs::paths::home_dir();
    }
    if let Some(rest) = t.strip_prefix("~/") {
        return nfua_common_rs::paths::home_dir().join(rest);
    }
    PathBuf::from(t)
}

/// Read and validate an import JSON file without modifying anything.
pub fn parse_import_file(file_path: &Path) -> Result<Vec<Rule>, StoreError> {
    use std::io::Read;
    let meta = fs::metadata(file_path).map_err(|e| StoreError::Io(e.to_string()))?;
    if !meta.is_file() {
        return Err(StoreError::Io(format!(
            "{} is not a regular file",
            file_path.display()
        )));
    }
    if meta.len() > MAX_IMPORT_BYTES {
        return Err(StoreError::Validation(format!(
            "{} is too large to be a rules bundle ({} bytes, limit {MAX_IMPORT_BYTES})",
            file_path.display(),
            meta.len()
        )));
    }
    let mut raw_text = String::new();
    fs::File::open(file_path)
        .and_then(|f| f.take(MAX_IMPORT_BYTES + 1).read_to_string(&mut raw_text))
        .map_err(|e| StoreError::Io(e.to_string()))?;
    let mut raw: Value =
        serde_json::from_str(&raw_text).map_err(|e| StoreError::Validation(e.to_string()))?;
    if raw.is_array() {
        raw = json!({
            "version": SCHEMA_VERSION,
            "rules": raw,
        });
    }
    let mut doc = model::normalize_document_value(&raw).map_err(|e| StoreError::Validation(e.0))?;
    // Security HIGH #4: imported macro rules ALWAYS start disabled until reviewed & enabled.
    for r in &mut doc.rules {
        if let Rule::Macro(m) = r {
            m.enabled = false;
        }
    }
    Ok(doc.rules)
}

#[derive(Debug, Clone)]
pub struct ImportSummary {
    pub mode: String,
    pub added: usize,
    pub updated: usize,
    pub skipped: usize,
    pub total: usize,
    pub dry_run: bool,
    pub target: String,
    pub conflicts: Vec<String>,
    pub commands: Vec<String>,
}

impl ImportSummary {
    pub fn to_json(&self) -> Value {
        json!({
            "mode": self.mode,
            "added": self.added,
            "updated": self.updated,
            "skipped": self.skipped,
            "total": self.total,
            "dry_run": self.dry_run,
            "target": self.target,
            "conflicts": self.conflicts,
            "commands": self.commands,
        })
    }
}

pub fn find_id_conflicts(existing: &[Rule], imported: &[Rule]) -> Vec<(String, String)> {
    let by_id: HashMap<&str, &str> = existing
        .iter()
        .map(|r| (r.id(), r.name()))
        .collect();
    let mut out = Vec::new();
    for r in imported {
        if let Some(&ex_name) = by_id.get(r.id()) {
            out.push((r.id().to_string(), ex_name.to_string()));
        }
    }
    out
}

#[allow(dead_code)]
pub fn merge_imported_rules(
    existing: &[Rule],
    imported: &[Rule],
    replace: bool,
) -> (Vec<Rule>, ImportSummary) {
    merge_imported_rules_with_policy(existing, imported, replace, false)
}

pub fn merge_imported_rules_with_policy(
    existing: &[Rule],
    imported: &[Rule],
    replace: bool,
    overwrite_conflicts: bool,
) -> (Vec<Rule>, ImportSummary) {
    let cmd_lines: Vec<String> = model::collect_imported_commands(imported)
        .into_iter()
        .map(|c| format!("[{}] {}: {}", c.step_kind, c.rule_name, c.command))
        .collect();

    if replace {
        let mut merged = imported.to_vec();
        for r in &mut merged {
            if let Rule::Macro(m) = r {
                m.enabled = false;
            }
        }
        let total = merged.len();
        return (
            merged,
            ImportSummary {
                mode: "replace".into(),
                added: total,
                updated: 0,
                skipped: 0,
                total,
                dry_run: false,
                target: String::new(),
                conflicts: Vec::new(),
                commands: cmd_lines,
            },
        );
    }

    let mut by_id: HashMap<String, usize> = existing
        .iter()
        .enumerate()
        .map(|(i, r)| (r.id().to_string(), i))
        .collect();
    let mut merged = existing.to_vec();
    let mut added = 0usize;
    let mut updated = 0usize;
    let mut skipped = 0usize;
    let mut conflicts = Vec::new();
    for r in imported {
        let mut candidate = r.clone();
        if let Rule::Macro(m) = &mut candidate {
            m.enabled = false;
        }
        if let Some(&idx) = by_id.get(candidate.id()) {
            if overwrite_conflicts {
                merged[idx] = candidate;
                updated += 1;
            } else {
                conflicts.push(candidate.id().to_string());
                skipped += 1;
            }
        } else {
            by_id.insert(candidate.id().to_string(), merged.len());
            merged.push(candidate);
            added += 1;
        }
    }
    let total = merged.len();
    (
        merged,
        ImportSummary {
            mode: "merge".into(),
            added,
            updated,
            skipped,
            total,
            dry_run: false,
            target: String::new(),
            conflicts,
            commands: cmd_lines,
        },
    )
}

#[allow(dead_code)]
pub fn import_file(
    file_path: &Path,
    target_path: Option<&Path>,
    replace: bool,
    dry_run: bool,
    env_map: Option<&HashMap<String, String>>,
) -> Result<(Vec<Rule>, ImportSummary), StoreError> {
    import_file_with_policy(file_path, target_path, replace, false, dry_run, env_map)
}

pub fn import_file_with_policy(
    file_path: &Path,
    target_path: Option<&Path>,
    replace: bool,
    overwrite_conflicts: bool,
    dry_run: bool,
    env_map: Option<&HashMap<String, String>>,
) -> Result<(Vec<Rule>, ImportSummary), StoreError> {
    let imported = parse_import_file(file_path)?;
    let owned;
    let p = match target_path {
        Some(p) => p,
        None => {
            owned = rules_path(env_map);
            &owned
        }
    };
    let (doc, err) = load_rules_checked(Some(p), env_map);
    if let Some(reason) = err {
        if !dry_run {
            return Err(StoreError::Corrupt(reason));
        }
    }
    let (merged, mut summary) =
        merge_imported_rules_with_policy(&doc.rules, &imported, replace, overwrite_conflicts);
    summary.dry_run = dry_run;
    summary.target = p.to_string_lossy().into_owned();
    if !dry_run {
        save_rules(&merged, Some(p), env_map, false)?;
    }
    Ok((merged, summary))
}

#[cfg(test)]
mod import_path_tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nfua-macros-import-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).expect("temp dir");
        d
    }

    #[test]
    fn tilde_paths_expand_to_home() {
        let home = nfua_common_rs::paths::home_dir();
        assert_eq!(expand_user_path("~"), home);
        assert_eq!(expand_user_path("  ~/x/rules.json "), home.join("x/rules.json"));
        assert_eq!(expand_user_path("/tmp/~/a"), PathBuf::from("/tmp/~/a"));
        assert_eq!(expand_user_path("~other/a"), PathBuf::from("~other/a"));
    }

    #[test]
    fn malformed_and_hostile_import_files_are_refused_cleanly() {
        let d = tmp("hostile");
        // Directory, missing file, empty, truncated, wrong shape, invalid UTF-8.
        assert!(parse_import_file(&d).is_err());
        assert!(parse_import_file(&d.join("missing.json")).is_err());
        for (name, body) in [
            ("empty.json", &b""[..]),
            ("trunc.json", &b"{\"rules\": [{\"type\": \"snip"[..]),
            ("shape.json", &b"{\"rules\": 42}"[..]),
            ("bytes.json", &b"\xff\xfe\x00garbage"[..]),
        ] {
            let p = d.join(name);
            fs::write(&p, body).expect("write");
            assert!(parse_import_file(&p).is_err(), "{name}");
        }
        // Oversized bundles are refused before being read into memory.
        let big = d.join("big.json");
        let f = fs::File::create(&big).expect("create");
        f.set_len(MAX_IMPORT_BYTES + 1).expect("sparse file");
        let err = parse_import_file(&big).unwrap_err().to_string();
        assert!(err.contains("too large"), "{err}");
        let _ = fs::remove_dir_all(&d);
    }
}
