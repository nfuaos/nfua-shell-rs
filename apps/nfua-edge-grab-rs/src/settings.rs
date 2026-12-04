//! Settings (`~/.config/nfua/edge-grab/settings.json`), CLI `--status`/`--keys`/`--get`/`--set`,
//! and `/proc` PID discovery for the current `DISPLAY`.

use std::env;
use std::fs;
use std::path::PathBuf;

use nfua_common_rs::config;
use serde_json::{json, Value};

use crate::scale::{self, ZoneSizes};

pub const UNIT_NAME: &str = "nfua-edge-grab";
pub const UNIT_DESCRIPTION: &str = "Window edge resize and snapping";
pub const KEY_KEEP_SIZE: &str = "keep_size_on_compositor_switch";
pub const KEY_NO_INVISIBLE_BORDERS: &str = "no_invisible_borders";

pub const ALL_KEYS: &[&str] = &[KEY_KEEP_SIZE, KEY_NO_INVISIBLE_BORDERS];

pub fn settings_path() -> PathBuf {
    if let Ok(cfg) = env::var("XDG_CONFIG_HOME") {
        if !cfg.is_empty() {
            return PathBuf::from(cfg).join("nfua/edge-grab/settings.json");
        }
    }
    let home = env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join(".config/nfua/edge-grab/settings.json")
}

/// Read boolean setting from `$XDG_CONFIG_HOME/nfua/edge-grab/settings.json` (live, no restart).
/// `env_var=0` forces false for the process; missing file/key returns `default`.
pub fn setting_bool(key: &str, env_var: &str, default: bool) -> bool {
    if let Ok(e) = env::var(env_var) {
        if !e.is_empty() {
            if let Ok(n) = e.trim().parse::<i32>() {
                if n == 0 {
                    return false;
                }
            }
        }
    }
    let path = settings_path();
    let Ok(raw) = fs::read_to_string(&path) else {
        return default;
    };
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) {
        if let Some(v) = map.get(key) {
            if let Some(b) = v.as_bool() {
                return b;
            }
            if let Some(n) = v.as_i64() {
                return n != 0;
            }
        }
    }
    default
}

pub fn keep_enabled() -> bool {
    setting_bool(KEY_KEEP_SIZE, "EDGE_GRAB_KEEP_SIZE", true)
}

pub fn no_invisible_borders_enabled() -> bool {
    setting_bool(
        KEY_NO_INVISIBLE_BORDERS,
        "EDGE_GRAB_NO_INVISIBLE_BORDERS",
        true,
    )
}

pub fn normalize_display(d: &str) -> String {
    match d.rfind(':') {
        Some(colon) => match d[colon..].find('.') {
            Some(dot) => d[..colon + dot].to_string(),
            None => d.to_string(),
        },
        None => d.to_string(),
    }
}

/// Find running `edge-grab` / `nfua-edge-grab-rs` processes owned by this UID on `display`.
pub fn running_pids_on_display(display: &str) -> Vec<u32> {
    let want = normalize_display(display);
    if want.is_empty() {
        return Vec::new();
    }
    let my_uid = unsafe { libc::getuid() };
    let my_pid = std::process::id();
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return found;
    };
    for ent in entries.flatten() {
        let fname = ent.file_name();
        let Ok(pid) = fname.to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == my_pid {
            continue;
        }
        let comm_path = ent.path().join("comm");
        let Ok(comm) = fs::read_to_string(&comm_path) else {
            continue;
        };
        let comm = comm.trim();
        let mut is_eg = matches!(comm, "edge-grab" | "nfua-edge-grab" | "nfua-edge-grab-");
        if !is_eg {
            if let Ok(cmdline) = fs::read(ent.path().join("cmdline")) {
                if let Some(arg0) = cmdline.split(|&b| b == 0).next() {
                    let arg0_str = String::from_utf8_lossy(arg0);
                    let base = std::path::Path::new(arg0_str.as_ref())
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("");
                    is_eg = matches!(base, "edge-grab" | "nfua-edge-grab" | "nfua-edge-grab-rs");
                }
            }
        }
        if !is_eg {
            continue;
        }
        // Check UID via /proc/<pid>/status
        let Ok(status) = fs::read_to_string(ent.path().join("status")) else {
            continue;
        };
        let uid_ok = status.lines().any(|l| {
            l.starts_with("Uid:")
                && l.split_whitespace()
                    .nth(1)
                    .and_then(|u| u.parse::<u32>().ok())
                    == Some(my_uid)
        });
        if !uid_ok {
            continue;
        }
        let Ok(env_bytes) = fs::read(ent.path().join("environ")) else {
            continue;
        };
        let mut proc_disp = String::new();
        for part in env_bytes.split(|&b| b == 0) {
            if let Some(rest) = part.strip_prefix(b"DISPLAY=") {
                proc_disp = normalize_display(&String::from_utf8_lossy(rest));
                break;
            }
        }
        if proc_disp == want {
            found.push(pid);
        }
    }
    found.sort_unstable();
    found
}

pub fn build_status_json() -> Value {
    let display = normalize_display(&env::var("DISPLAY").unwrap_or_default());
    let pids = running_pids_on_display(&display);
    let sc = scale::shell_scale();
    let mut zones = ZoneSizes::from_scale(if sc > 0.0 { sc } else { 1.0 });
    zones.apply_in_top_env();
    let binary = env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "nfua-edge-grab-rs".to_string());
    let snap_assist = env::var("EDGE_GRAB_SNAP")
        .ok()
        .and_then(|v| v.trim().parse::<i32>().ok())
        .map(|n| n != 0)
        .unwrap_or(true);

    json!({
        "unit": UNIT_NAME,
        "description": UNIT_DESCRIPTION,
        "display": display,
        "pids": pids,
        "running": !pids.is_empty(),
        "binary": binary,
        "scale": if sc > 0.0 { Some(sc) } else { None },
        "frame_px": zones.frame_px,
        "in_top_px": zones.in_top,
        "corner_px": zones.corner,
        "outline_px": zones.outline,
        "snap_assist": snap_assist,
        "settings": {
            KEY_KEEP_SIZE: keep_enabled(),
            KEY_NO_INVISIBLE_BORDERS: no_invisible_borders_enabled(),
        }
    })
}

pub fn get_key(key: &str) -> Option<Value> {
    match key {
        KEY_KEEP_SIZE => Some(Value::Bool(keep_enabled())),
        KEY_NO_INVISIBLE_BORDERS => Some(Value::Bool(no_invisible_borders_enabled())),
        _ => None,
    }
}

pub fn set_key(key: &str, raw_val: &str) -> Result<Value, String> {
    if !ALL_KEYS.contains(&key) {
        return Err(format!("unknown key: {key}"));
    }
    let val = match raw_val.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => true,
        "false" | "0" | "no" | "off" => false,
        _ => return Err(format!("invalid bool value for {key}: {raw_val}")),
    };
    let path = settings_path();
    let mut map = config::read(&path);
    map.insert(key.to_string(), Value::Bool(val));
    config::atomic_write_json(&path, &map).map_err(|e| format!("write settings: {e}"))?;
    Ok(Value::Bool(val))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_display_odd_inputs() {
        assert_eq!(normalize_display("nocolon"), "nocolon");
        assert_eq!(normalize_display(":"), ":");
        assert_eq!(normalize_display("host:1.2.3"), "host:1");
        assert_eq!(normalize_display("/tmp/.X11-unix/X0"), "/tmp/.X11-unix/X0");
    }

    #[test]
    fn test_set_key_rejects_unknown_and_invalid() {
        assert!(set_key("../../etc/passwd", "true").is_err());
        assert!(set_key(KEY_KEEP_SIZE, "maybe").is_err());
        assert!(set_key(KEY_KEEP_SIZE, "").is_err());
        assert!(get_key("nope").is_none());
    }

    #[test]
    fn test_normalize_display() {
        assert_eq!(normalize_display(":0.0"), ":0");
        assert_eq!(normalize_display(":470"), ":470");
        assert_eq!(normalize_display("localhost:10.0"), "localhost:10");
        assert_eq!(normalize_display(""), "");
    }
}
