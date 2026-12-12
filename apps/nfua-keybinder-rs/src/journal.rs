//! Append-only undo journal: `~/.config/nfua/keybinder/changes.jsonl`.
//! 1:1 port of `nfua_keybinder/journal.py`.

use crate::store;
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

pub fn path() -> PathBuf {
    store::folder().join("changes.jsonl")
}

pub fn entries() -> Vec<Value> {
    let Ok(raw) = fs::read_to_string(path()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(t) {
            out.push(v);
        }
    }
    out
}

pub fn add(mut entry: Map<String, Value>) -> Result<Value, String> {
    fs::create_dir_all(store::folder()).map_err(|e| e.to_string())?;
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(libc::O_CLOEXEC)
        .mode(0o600)
        .open(path())
        .map_err(|e| e.to_string())?;
    // One writer at a time: the next id is read and the line appended under the same lock, so
    // two programs writing at once never hand out the same id. The lock goes with the file.
    // SAFETY: `f` is an open file descriptor for the whole call.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let max_id = entries()
        .iter()
        .filter_map(|e| e.get("id").and_then(Value::as_u64))
        .max()
        .unwrap_or(0);
    entry.insert("id".into(), Value::from(max_id + 1));
    if !entry.contains_key("time") {
        entry.insert("time".into(), Value::from(store::now_iso()));
    }
    let val = Value::Object(entry);
    let mut line = serde_json::to_string(&val).map_err(|e| e.to_string())?;
    line.push('\n');
    // A single write with O_APPEND: the line lands whole at the end, never interleaved.
    f.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
    f.sync_all().map_err(|e| e.to_string())?;
    Ok(val)
}

pub fn undone_ids(es: &[Value]) -> HashSet<u64> {
    es.iter()
        .filter_map(|e| e.get("undo_of").and_then(Value::as_u64))
        .collect()
}

pub fn effective(es: &[Value]) -> Vec<Value> {
    let gone = undone_ids(es);
    es.iter()
        .filter(|e| {
            let is_undo = e.get("undo_of").and_then(Value::as_u64).is_some();
            let id = e.get("id").and_then(Value::as_u64).unwrap_or(0);
            let p_undo = e.get("partial_undo_of").and_then(Value::as_u64);
            !is_undo && !gone.contains(&id) && !p_undo.map(|x| gone.contains(&x)).unwrap_or(false)
        })
        .cloned()
        .collect()
}

pub fn last_undoable() -> Option<Value> {
    let es = entries();
    effective(&es)
        .into_iter()
        .rfind(|e| e.get("partial_undo_of").is_none())
}

pub fn changed_keys() -> Vec<String> {
    let es = entries();
    let mut first: HashMap<String, Option<String>> = HashMap::new();
    let mut last: HashMap<String, Option<String>> = HashMap::new();
    for e in effective(&es) {
        if let Some(ops) = e.get("ops").and_then(Value::as_array) {
            for op in ops {
                if op.get("kind").and_then(Value::as_str) != Some("xfconf") {
                    continue;
                }
                let Some(p) = op.get("path").and_then(Value::as_str) else {
                    continue;
                };
                if p.ends_with("/override") || p.ends_with("/startup-notify") {
                    continue;
                }
                let before = op.get("before").and_then(Value::as_str).map(String::from);
                let after = op.get("after").and_then(Value::as_str).map(String::from);
                first.entry(p.to_string()).or_insert(before);
                last.insert(p.to_string(), after);
            }
        }
    }
    let set: BTreeSet<String> = last
        .into_iter()
        .filter(|(p, after)| first.get(p).map(|b| b != after).unwrap_or(true))
        .map(|(p, _)| p)
        .collect();
    set.into_iter().collect()
}
