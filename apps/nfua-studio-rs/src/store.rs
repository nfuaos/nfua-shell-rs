//! Backup-before-write & undo store for user icon choices mirroring `nfua_studio/store.py`.

use crate::gate;
use crate::userlayer::{self, ChoiceEntry};
use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const SHORT: &str = "studio";
pub const KEEP: usize = 50;

pub fn backup_dir() -> PathBuf {
    paths::app_dir(XdgKind::State, SHORT)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::State).join("nfua").join(SHORT))
        .join("backups")
}

/// Backup files, newest last.
pub fn backups() -> Vec<PathBuf> {
    let dir = backup_dir();
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("icons-") && n.ends_with(".json"))
        .collect();
    names.sort();
    names.into_iter().map(|n| dir.join(n)).collect()
}

pub fn format_timestamp_now() -> String {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&now, &mut tm);
    }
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

pub fn format_date_today() -> String {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&now, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday
    )
}

fn what_path(backup: &Path) -> PathBuf {
    let s = backup.to_string_lossy();
    let stem = s.strip_suffix(".json").unwrap_or(&s);
    PathBuf::from(format!("{stem}.what"))
}

pub fn what_of(backup: &Path) -> String {
    fs::read_to_string(what_path(backup))
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn make_backup(what: &str) -> Result<PathBuf, String> {
    let p = userlayer::user_file();
    let d = backup_dir();
    fs::create_dir_all(&d).map_err(|e| format!("cannot create backup dir: {e}"))?;
    let text = match fs::read_to_string(&p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            json!({"_studio_absent": true}).to_string()
        }
        Err(e) => return Err(format!("cannot read current icon choices: {e}")),
    };
    let stamp = format_timestamp_now();
    let mut n = 0u32;
    let target = loop {
        let cand = d.join(format!("icons-{stamp}-{n:03}.json"));
        if !cand.exists() {
            break cand;
        }
        n += 1;
    };
    config::atomic_write_text(&target, &text).map_err(|e| e.to_string())?;
    if !what.is_empty() {
        let _ = config::atomic_write_text(&what_path(&target), &format!("{what}\n"));
    }
    let all = backups();
    if all.len() > KEEP {
        for old in &all[..all.len() - KEEP] {
            let _ = fs::remove_file(old);
            let _ = fs::remove_file(what_path(old));
        }
    }
    Ok(target)
}

#[derive(Debug)]
pub enum StoreError {
    Refused(gate::Refused),
    Failed(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(r) => write!(f, "{r}"),
            Self::Failed(s) => f.write_str(s),
        }
    }
}

/// Save `{slot: Some(entry) | None}` with gate check and automatic backup.
pub fn save(
    changes: &BTreeMap<String, Option<ChoiceEntry>>,
    what: &str,
) -> Result<BTreeMap<String, ChoiceEntry>, StoreError> {
    gate::check().map_err(StoreError::Refused)?;
    save_past_gate(changes, what)
}

/// File part of [`save`]; only for callers that already passed the gate (and for unit tests, whose
/// files are temporary ones).
pub(crate) fn save_past_gate(
    changes: &BTreeMap<String, Option<ChoiceEntry>>,
    what: &str,
) -> Result<BTreeMap<String, ChoiceEntry>, StoreError> {
    if changes.is_empty() {
        return Ok(userlayer::user_choices());
    }
    for (sid, e) in changes {
        userlayer::check_entry(sid, e.as_ref()).map_err(StoreError::Failed)?;
    }
    make_backup(what).map_err(StoreError::Failed)?;
    userlayer::write_user_choices(changes).map_err(StoreError::Failed)
}

pub fn reset_all() -> Result<BTreeMap<String, ChoiceEntry>, StoreError> {
    gate::check().map_err(StoreError::Refused)?;
    let cur = userlayer::user_choices();
    let mut changes = BTreeMap::new();
    for sid in cur.keys() {
        changes.insert(sid.clone(), None);
    }
    save(&changes, "Reset all icons")
}

/// Restore the last backup. Returns what was undone (`""` when nothing to undo).
pub fn undo() -> Result<String, StoreError> {
    gate::check().map_err(StoreError::Refused)?;
    undo_past_gate()
}

/// File part of [`undo`], same rule as [`save_past_gate`].
pub(crate) fn undo_past_gate() -> Result<String, StoreError> {
    let have = backups();
    let Some(last) = last_backup(&have) else {
        return Ok(String::new());
    };
    let text = fs::read_to_string(last).map_err(|e| StoreError::Failed(e.to_string()))?;
    let p = userlayer::user_file();
    let parsed: Option<Value> = serde_json::from_str(&text).ok();
    let is_absent = parsed
        .as_ref()
        .and_then(|v| v.get("_studio_absent"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && parsed
            .as_ref()
            .and_then(Value::as_object)
            .map(|o| o.len() == 1)
            .unwrap_or(false);
    if is_absent {
        if let Err(e) = fs::remove_file(&p) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(StoreError::Failed(e.to_string()));
            }
        }
    } else {
        config::atomic_write_text(&p, &text).map_err(|e| StoreError::Failed(e.to_string()))?;
    }
    let w = what_of(last);
    let what = if w.is_empty() {
        "the last change".to_string()
    } else {
        w
    };
    let _ = fs::remove_file(last);
    let _ = fs::remove_file(what_path(last));
    Ok(what)
}

fn last_backup(have: &[PathBuf]) -> Option<&PathBuf> {
    have.last()
}
