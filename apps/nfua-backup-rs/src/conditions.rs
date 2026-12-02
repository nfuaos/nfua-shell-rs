//! Wait conditions (Game Mode, power-saver profile, low battery) mirroring `nfua_backup.conditions`.

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::safety;

/// Search `PATH` for an executable named `name`.
pub fn which(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return is_executable(&p).then_some(p);
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(name);
        if is_executable(&cand) {
            return Some(cand);
        }
    }
    None
}

fn is_executable(p: &Path) -> bool {
    fs::metadata(p)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

/// True when Game Mode is currently active.
pub fn game_mode() -> bool {
    if let Ok(v) = env::var("NFUA_BACKUP_GAMEMODE") {
        let low = v.trim().to_ascii_lowercase();
        return matches!(low.as_str(), "1" | "on" | "true" | "yes");
    }
    if safety::in_harness() {
        return false;
    }
    let Some(bin) = which("nfua-gamemode") else {
        return false;
    };
    let Ok(out) = Command::new(bin).arg("--status").output() else {
        return false;
    };
    let Ok(val) = serde_json::from_slice::<Value>(&out.stdout) else {
        return false;
    };
    val.get("on").and_then(Value::as_bool).unwrap_or(false)
}

/// Current power-profiles-daemon profile (e.g. `"power-saver"`, `"balanced"`).
pub fn power_profile() -> Option<String> {
    if let Ok(v) = env::var("NFUA_BACKUP_POWER_PROFILE") {
        let trimmed = v.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    if safety::in_harness() {
        return None;
    }
    let bin = which("powerprofilesctl")?;
    let out = Command::new(bin).arg("get").output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// Returns `(on_battery_discharging, lowest_charge_percent)`.
pub fn battery() -> (bool, Option<i32>) {
    let root = env::var_os("NFUA_BACKUP_SYSFS")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/sys/class/power_supply"));
    let Ok(rd) = fs::read_dir(&root) else {
        return (false, None);
    };
    let mut on_batt = false;
    let mut low: Option<i32> = None;
    let read_trim = |dir: &Path, file: &str| -> String {
        fs::read_to_string(dir.join(file))
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if read_trim(&p, "type") != "Battery" || read_trim(&p, "scope") == "Device" {
            continue;
        }
        if read_trim(&p, "status") == "Discharging" {
            on_batt = true;
        }
        if let Ok(c) = read_trim(&p, "capacity").parse::<i32>() {
            low = Some(match low {
                Some(prev) => prev.min(c),
                None => c,
            });
        }
    }
    (on_batt, low)
}

/// Reasons why a backup should wait right now; empty means good to go.
pub fn reasons() -> Vec<String> {
    let mut out = Vec::new();
    if game_mode() {
        out.push("Game Mode is on".to_string());
    }
    if power_profile().as_deref() == Some("power-saver") {
        out.push("power saving is on".to_string());
    }
    let (on_batt, low) = battery();
    if on_batt {
        if let Some(pct) = low {
            if pct <= 20 {
                out.push(format!("the battery is low ({pct}%)"));
            }
        }
    }
    out
}
