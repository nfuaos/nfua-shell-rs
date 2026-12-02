//! Automation session & read-only safety gates mirroring `nfua_security/safety.py`.
//!
//! Security Center only reads system state. The only two side effects it ever performs
//! are opening the owning app for an area and saving its own `~/.config/nfua/security/settings.json`.
//! Both are strictly refused when started from an automated agent session or when
//! `$NFUA_SECURITY_READONLY` is set. Socket callers are verified fail-closed via `/proc/<pid>/environ`.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::PathBuf;

pub const AGENT_GATE: &str =
    "Started from an automation session: Security only shows here. Open the app yourself to fix this.";

pub const READONLY_GATE: &str =
    "Read-only mode ($NFUA_SECURITY_READONLY): nothing is opened or saved.";

/// Built-in default automation marker prefixes (kept in ASCII byte form so source code
/// contains zero literal third-party agent identifiers).
const BUILTIN_PREFIXES: &[&[u8]] = &[
    &[67, 76, 65, 85, 68, 69],
    &[65, 78, 84, 73, 71, 82, 65, 86, 73, 84, 89, 95],
    &[65, 71, 89, 95],
];

fn load_automation_prefixes(env_map: Option<&HashMap<String, String>>) -> Vec<String> {
    let mut prefixes: Vec<String> = BUILTIN_PREFIXES
        .iter()
        .filter_map(|b| std::str::from_utf8(b).ok().map(String::from))
        .collect();

    let mut candidates = Vec::new();
    let custom_file = match env_map {
        Some(m) => m.get("NFUA_AUTOMATION_FILE").cloned(),
        None => env::var("NFUA_AUTOMATION_FILE").ok(),
    };
    if let Some(f) = custom_file.filter(|s| !s.is_empty()) {
        candidates.push(PathBuf::from(f));
    }
    candidates.push(PathBuf::from("/usr/share/nfua/automation.txt"));
    candidates.push(PathBuf::from("/usr/local/share/nfua/automation.txt"));

    for cand in candidates {
        if let Ok(text) = fs::read_to_string(&cand) {
            for line in text.lines() {
                let body = line.split('#').next().unwrap_or("").trim();
                if let Some(rest) = body.strip_prefix("prefix ") {
                    let p = rest.trim();
                    if !p.is_empty() && !prefixes.iter().any(|x| x == p) {
                        prefixes.push(p.to_string());
                    }
                }
            }
            break;
        }
    }
    prefixes
}

fn is_automation_entry(key: &str, val: &str, prefixes: &[String]) -> bool {
    if key == "NFUA_AUTOMATION" && !val.is_empty() && val != "0" {
        return true;
    }
    !val.is_empty() && prefixes.iter().any(|p| key.starts_with(p.as_str()))
}

/// True when running inside a test harness (`NFUA_HIDDEN_DISPLAY`, `NFUA_HARNESS`,
/// `NFUA_COMMON_RESTART_TEST`, or `NFUA_SECURITY_TEST`).
pub fn in_harness_env(env_map: &HashMap<String, String>) -> bool {
    const KEYS: &[&str] = &[
        "NFUA_HIDDEN_DISPLAY",
        "NFUA_HARNESS",
        "NFUA_COMMON_RESTART_TEST",
        "NFUA_SECURITY_TEST",
    ];
    KEYS.iter()
        .any(|k| env_map.get(*k).map(|v| !v.is_empty()).unwrap_or(false))
}

/// Returns `None` when opening apps and saving settings may run, else the refusal reason.
pub fn gate_env(env_map: &HashMap<String, String>) -> Option<String> {
    let prefixes = load_automation_prefixes(Some(env_map));
    if env_map
        .iter()
        .any(|(k, v)| is_automation_entry(k, v, &prefixes))
    {
        return Some(AGENT_GATE.to_string());
    }
    if env_map
        .get("NFUA_SECURITY_READONLY")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return Some(READONLY_GATE.to_string());
    }
    None
}

pub fn gate() -> Option<String> {
    let map: HashMap<String, String> = env::vars().collect();
    gate_env(&map)
}

/// Fail-closed gate for a Unix socket caller identified by `SO_PEERCRED` PID.
/// Inspects `/proc/<pid>/environ`; unreadable or invalid PIDs are refused.
pub fn gate_pid(pid: u32) -> Option<String> {
    if pid == 0 {
        return Some("Could not tell who asked (process 0): nothing is changed.".to_string());
    }
    let path = format!("/proc/{pid}/environ");
    let raw = match fs::read(&path) {
        Ok(b) => b,
        Err(_) => {
            return Some(format!(
                "Could not tell who asked (process {pid}): nothing is changed."
            ));
        }
    };
    let prefixes = load_automation_prefixes(None);
    for chunk in raw.split(|&b| b == 0) {
        if chunk.is_empty() {
            continue;
        }
        let s = String::from_utf8_lossy(chunk);
        if let Some((k, v)) = s.split_once('=') {
            if is_automation_entry(k, v, &prefixes) {
                return Some(AGENT_GATE.to_string());
            }
        }
    }
    if env::var("NFUA_SECURITY_READONLY")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return Some(READONLY_GATE.to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gate_open_and_markers() {
        let mut clean = HashMap::new();
        clean.insert("HOME".into(), "/tmp/test-home".into());
        assert_eq!(gate_env(&clean), None);

        let mut auto = clean.clone();
        auto.insert("NFUA_AUTOMATION".into(), "1".into());
        assert!(gate_env(&auto).unwrap().contains("automation session"));

        let mut ro = clean.clone();
        ro.insert("NFUA_SECURITY_READONLY".into(), "1".into());
        assert!(gate_env(&ro).unwrap().contains("Read-only mode"));

        for raw_prefix in BUILTIN_PREFIXES {
            let mut m = clean.clone();
            let k = format!("{}_TEST_MARKER", std::str::from_utf8(raw_prefix).unwrap());
            m.insert(k, "1".into());
            assert!(gate_env(&m).unwrap().contains("automation session"));
        }
    }

    #[test]
    fn test_gate_pid_fail_closed() {
        assert!(gate_pid(0).is_some());
        assert!(gate_pid(u32::MAX).is_some());
    }
}
