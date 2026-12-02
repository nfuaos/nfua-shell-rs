//! Settings, ignore list, and watchdog history for System Check (`nfua-common-rs` cli + config).

use crate::safety;
use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub const APP: &str = "nfua-syscheck";
pub const CFG_APP: &str = "syscheck";
pub const STATE_APP: &str = "syscheck";
pub const DISPLAY_NAME: &str = "System Check";
pub const VERSION: &str = "0.1.0";

pub fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "light", "dark"],
            "look: follow the apps setting, or light / dark",
        ),
    );
    t.insert(
        "watchdog_enabled",
        KeySpec::bool(
            false,
            "opt-in 2-3 hour background watchdog timer (disabled by default)",
        ),
    );
    t.insert(
        "watchdog_mode",
        KeySpec::word(
            "notify",
            &["notify", "autoclose"],
            "watchdog action: notify in Action Center or auto-close stuck hidden GPU apps",
        ),
    );
    t.insert(
        "watchdog_hours",
        KeySpec::int(2, 2, 3, "watchdog check cadence in hours (2 or 3)"),
    );
    t.insert(
        "idle_minutes",
        KeySpec::int(
            30,
            5,
            240,
            "minutes idle with 0 mapped windows before flagging hidden GPU process",
        ),
    );
    t
}

pub fn settings_path() -> PathBuf {
    paths::app_dir(XdgKind::Config, CFG_APP)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join(CFG_APP))
        .join("settings.json")
}

pub fn ignore_path() -> PathBuf {
    paths::app_dir(XdgKind::Config, CFG_APP)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join(CFG_APP))
        .join("ignore.json")
}

pub fn history_path() -> PathBuf {
    paths::app_dir(XdgKind::State, STATE_APP)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::State).join("nfua").join(STATE_APP))
        .join("history.json")
}

pub fn load() -> Map<String, Value> {
    let raw = config::read(&settings_path());
    key_table().effective(&raw)
}

pub fn save(changes: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let table = key_table();
    let vals = table.parse_many(changes)?;
    let p = settings_path();
    if !safety::can_write_config(&p) {
        return Err(safety::gate(false).unwrap_or_else(|| "Refused in read-only session.".into()));
    }
    if let Some(par) = p.parent() {
        let _ = fs::create_dir_all(par);
    }
    config::merge_write(&p, &vals, &[], true)?;
    Ok(vals)
}

pub fn load_ignore() -> Vec<String> {
    let p = ignore_path();
    let Ok(text) = fs::read_to_string(&p) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let mut set = BTreeSet::new();
    if let Some(arr) = val.get("apps").and_then(Value::as_array) {
        for x in arr {
            if let Some(s) = x.as_str() {
                let t = s.trim().to_ascii_lowercase();
                if !t.is_empty() {
                    set.insert(t);
                }
            }
        }
    } else if let Some(arr) = val.as_array() {
        for x in arr {
            if let Some(s) = x.as_str() {
                let t = s.trim().to_ascii_lowercase();
                if !t.is_empty() {
                    set.insert(t);
                }
            }
        }
    }
    set.into_iter().collect()
}

pub fn add_ignore(app_key: &str) -> Result<Vec<String>, String> {
    let key = app_key.trim().to_ascii_lowercase();
    if key.is_empty() {
        return Ok(load_ignore());
    }
    let p = ignore_path();
    if !safety::can_write_config(&p) {
        return Err(safety::gate(false).unwrap_or_else(|| "Refused in read-only session.".into()));
    }
    let mut set: BTreeSet<String> = load_ignore().into_iter().collect();
    set.insert(key);
    let items: Vec<String> = set.into_iter().collect();
    if let Some(par) = p.parent() {
        let _ = fs::create_dir_all(par);
    }
    let body = serde_json::to_string_pretty(&json!({ "apps": items }))
        .map_err(|e| e.to_string())?
        + "\n";
    config::atomic_write_text(&p, &body).map_err(|e| e.to_string())?;
    Ok(items)
}

#[allow(dead_code)]
pub fn remove_ignore(app_key: &str) -> Result<Vec<String>, String> {
    let key = app_key.trim().to_ascii_lowercase();
    let p = ignore_path();
    if !safety::can_write_config(&p) {
        return Err(safety::gate(false).unwrap_or_else(|| "Refused in read-only session.".into()));
    }
    let items: Vec<String> = load_ignore().into_iter().filter(|x| x != &key).collect();
    if let Some(par) = p.parent() {
        let _ = fs::create_dir_all(par);
    }
    let body = serde_json::to_string_pretty(&json!({ "apps": items }))
        .map_err(|e| e.to_string())?
        + "\n";
    config::atomic_write_text(&p, &body).map_err(|e| e.to_string())?;
    Ok(items)
}

pub fn load_history(limit: usize) -> Vec<Value> {
    let p = history_path();
    let Ok(text) = fs::read_to_string(&p) else {
        return Vec::new();
    };
    let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    if arr.len() > limit {
        arr[arr.len() - limit..].to_vec()
    } else {
        arr
    }
}

fn format_local_time_now() -> (u64, String) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let t = ts as libc::time_t;
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    let formatted = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    );
    (ts, formatted)
}

pub fn append_history(mut entry: Map<String, Value>) -> bool {
    let p = history_path();
    if !safety::can_write_config(&p) {
        return false;
    }
    let mut rows = load_history(200);
    let (ts, time_s) = format_local_time_now();
    entry.entry("ts".to_string()).or_insert_with(|| json!(ts));
    entry
        .entry("time".to_string())
        .or_insert_with(|| json!(time_s));
    rows.push(Value::Object(entry));
    if rows.len() > 200 {
        let drop_n = rows.len() - 200;
        rows.drain(0..drop_n);
    }
    if let Some(par) = p.parent() {
        let _ = fs::create_dir_all(par);
    }
    if let Ok(body) = serde_json::to_string_pretty(&Value::Array(rows)) {
        let _ = config::atomic_write_text(&p, &format!("{body}\n"));
        return true;
    }
    false
}
