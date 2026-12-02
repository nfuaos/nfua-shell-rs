//! Airplane mode (`nfua-osd airplane key|toggle|on|off|status [--json]`)
//! mirroring `nfua-osd/radios.py` and `nfua_common.airplane`.

use nfua_common_rs::{config, paths};
use serde_json::{json, Map, Value};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const SYSTEM_DIRS: &[&str] = &[
    "/usr/", "/bin/", "/sbin/", "/lib/", "/lib32/", "/lib64/", "/libx32/", "/opt/", "/snap/",
];

#[derive(Debug, Clone)]
pub struct RadioInfo {
    pub idx: i32,
    pub rtype: String,
    pub name: String,
    pub soft: bool,
    pub hard: bool,
}

impl RadioInfo {
    pub fn to_json(&self) -> Value {
        json!({
            "idx": self.idx,
            "type": self.rtype,
            "name": self.name,
            "soft": self.soft,
            "hard": self.hard,
        })
    }
}

fn sysfs_root() -> PathBuf {
    if let Ok(s) = env::var("NFUA_OSD_SYSFS") {
        if !s.is_empty() {
            return PathBuf::from(s);
        }
    }
    if let Ok(sr) = env::var("NFUA_SYSROOT") {
        if !sr.is_empty() {
            return PathBuf::from(sr).join("sys");
        }
    }
    PathBuf::from("/sys")
}

fn handlers_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_OSD_INPUT_HANDLERS") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Ok(sr) = env::var("NFUA_SYSROOT") {
        if !sr.is_empty() {
            return PathBuf::from(sr).join("proc/bus/input/handlers");
        }
    }
    PathBuf::from("/proc/bus/input/handlers")
}

/// True when the kernel's `rfkill` input handler is registered (`Name=rfkill`).
pub fn kernel_handles() -> bool {
    let Ok(text) = fs::read_to_string(handlers_path()) else {
        return false;
    };
    text.lines().any(|line| {
        line.split_whitespace()
            .any(|tok| tok == "Name=rfkill")
    })
}

pub fn decide(mode: &str) -> &'static str {
    match mode {
        "toggle" => "toggle",
        "show" => "show",
        _ => {
            if kernel_handles() {
                "show"
            } else {
                "toggle"
            }
        }
    }
}

fn read_trim(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

/// List kernel rfkill radios from `<sysfs>/class/rfkill`.
pub fn radios() -> Vec<RadioInfo> {
    let base = sysfs_root().join("class").join("rfkill");
    let Ok(entries) = fs::read_dir(base) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        let Some(idx) = read_trim(&dir.join("index")).and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        let rtype = read_trim(&dir.join("type")).unwrap_or_default();
        let name = read_trim(&dir.join("name")).unwrap_or_default();
        let soft = read_trim(&dir.join("soft")).as_deref() == Some("1");
        let hard = read_trim(&dir.join("hard")).as_deref() == Some("1");
        out.push(RadioInfo {
            idx,
            rtype,
            name,
            soft,
            hard,
        });
    }
    out.sort_by_key(|r| r.idx);
    out
}

/// `Some(true)` = all radios soft-blocked, `Some(false)` = at least one unblocked, `None` = no radios.
pub fn state() -> Option<bool> {
    let list = radios();
    if list.is_empty() {
        None
    } else {
        Some(list.iter().all(|r| r.soft))
    }
}

/// Wait briefly after a kernel-handled RFKill press for sysfs state to settle.
pub fn settle(before: bool) -> bool {
    let deadline = Instant::now() + Duration::from_millis(150);
    let mut now = state().unwrap_or(before);
    while now == before && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(30));
        now = state().unwrap_or(before);
    }
    now
}

fn find_tool(name: &str) -> Option<PathBuf> {
    let in_test = paths::in_test();
    let path_var = env::var("PATH").unwrap_or_default();
    for dir in path_var.split(':').filter(|d| !d.is_empty()) {
        let cand = Path::new(dir).join(name);
        if cand.is_file() {
            if in_test {
                if let Ok(real) = fs::canonicalize(&cand) {
                    let s = real.to_string_lossy();
                    if SYSTEM_DIRS.iter().any(|p| s.starts_with(p)) {
                        return None;
                    }
                }
            }
            return Some(cand);
        }
    }
    if !in_test {
        for sbin in ["/usr/sbin", "/sbin"] {
            let cand = Path::new(sbin).join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn run_tool(name: &str, args: &[&str]) -> bool {
    let Some(exe) = find_tool(name) else {
        return false;
    };
    Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn snapshot_path() -> PathBuf {
    paths::xdg_base(paths::XdgKind::Data)
        .join("nfua")
        .join("shell")
        .join("airplane.json")
}

/// Enable or disable airplane mode, saving/restoring per-radio soft-block state.
pub fn set_mode(on: bool) -> Option<bool> {
    let snap_file = snapshot_path();
    let current = radios();
    if on {
        let mut snap = Map::new();
        snap.insert("v".into(), json!(1));
        snap.insert(
            "radios".into(),
            Value::Array(current.iter().map(RadioInfo::to_json).collect()),
        );
        let _ = config::atomic_write_json(&snap_file, &snap);
        let _ = run_tool("rfkill", &["block", "all"]);
        let _ = run_tool("nmcli", &["radio", "all", "off"]);
    } else {
        let saved = config::read(&snap_file);
        if let Some(arr) = saved.get("radios").and_then(Value::as_array) {
            for r in &current {
                let was_soft = arr
                    .iter()
                    .find(|e| {
                        e.get("idx").and_then(Value::as_i64) == Some(i64::from(r.idx))
                            || (e.get("type").and_then(Value::as_str) == Some(r.rtype.as_str())
                                && e.get("name").and_then(Value::as_str) == Some(r.name.as_str()))
                    })
                    .and_then(|e| e.get("soft").and_then(Value::as_bool))
                    .unwrap_or(false);
                if !was_soft {
                    let idx_s = r.idx.to_string();
                    let _ = run_tool("rfkill", &["unblock", &idx_s]);
                }
            }
            let _ = fs::remove_file(&snap_file);
        } else {
            let _ = run_tool("rfkill", &["unblock", "all"]);
        }
        let _ = run_tool("nmcli", &["radio", "all", "on"]);
    }
    state()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decide_modes() {
        assert_eq!(decide("toggle"), "toggle");
        assert_eq!(decide("show"), "show");
    }
}
