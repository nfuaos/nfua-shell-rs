//! The "already welcomed" marker: `~/.config/nfua/welcome/done` (JSON: how, time, version).
//!
//! Mirrors `nfua_welcome/marker.py`.

use crate::safety::{self, Refused, CFG_APP, VERSION};
use serde_json::{json, Map, Value};
use std::env;
use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub const NAME: &str = "done";
pub const HOWS: &[&str] = &["shown", "finished", "skipped", "installed"];

pub fn config_home() -> PathBuf {
    env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/tmp"));
            home.join(".config")
        })
}

pub fn folder() -> PathBuf {
    config_home().join("nfua").join(CFG_APP)
}

pub fn path() -> PathBuf {
    folder().join(NAME)
}

/// Fast-path single `stat()` check for `--first-sign-in`.
pub fn exists() -> bool {
    path().exists()
}

pub fn read() -> Option<Value> {
    let p = path();
    match fs::read_to_string(&p) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(v) if v.is_object() => Some(v),
            _ => Some(json!({ "how": "unknown" })),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => Some(json!({ "how": "unknown" })),
    }
}

pub fn write(how: &str, extra: Option<Map<String, Value>>) -> Result<Value, String> {
    if !HOWS.contains(&how) {
        return Err(format!("marker.write: invalid how {how:?}"));
    }
    let p = path();
    safety::check_write(&p).map_err(|e| e.0)?;
    if let Some(dir) = p.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut obj = Map::new();
    obj.insert("how".into(), json!(how));
    obj.insert("time".into(), json!(now));
    obj.insert("version".into(), json!(VERSION));
    if let Some(ex) = extra {
        for (k, v) in ex {
            obj.insert(k, v);
        }
    }
    let val = Value::Object(obj);
    let tmp = p.with_file_name(format!("{NAME}.tmp{}", std::process::id()));
    let body = serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?;
    {
        let mut f = File::create(&tmp).map_err(|e| e.to_string())?;
        f.write_all(body.as_bytes()).map_err(|e| e.to_string())?;
        f.flush().map_err(|e| e.to_string())?;
        let _ = f.sync_all();
    }
    fs::rename(&tmp, &p).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })?;
    Ok(val)
}

pub fn reset() -> Result<bool, Refused> {
    let p = path();
    safety::check_write(&p)?;
    match fs::remove_file(&p) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Refused(e.to_string())),
    }
}
