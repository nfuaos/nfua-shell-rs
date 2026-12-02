//! Strict read-only automation session gate matching `nfua_cleanup/gate.py`
//! and `nfua_common/automation.py`.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::PathBuf;

pub const REFUSAL_WORDS: &str =
    "Started from an automation session (agent-session variables): Disk Cleanup only \
     scans here (--scan --json, --plan). Open Disk Cleanup from the Start menu to delete files.";

const DEFAULT_PREFIXES: &[&str] = &["CLAUDE", "ANTIGRAVITY_", "AGY_"];

fn load_prefixes(env_map: Option<&HashMap<String, String>>) -> Vec<String> {
    let mut prefixes: Vec<String> = DEFAULT_PREFIXES.iter().map(|s| (*s).to_string()).collect();

    let mut candidates = Vec::new();
    let override_path = match env_map {
        Some(m) => m.get("NFUA_AUTOMATION_FILE").cloned(),
        None => env::var("NFUA_AUTOMATION_FILE").ok(),
    };
    if let Some(p) = override_path.filter(|s| !s.is_empty()) {
        candidates.push(PathBuf::from(p));
    }
    candidates.push(PathBuf::from("/usr/share/nfua/automation.txt"));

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

/// True when any agent-session marker variable is set in `env_map` (or `std::env::vars()`).
pub fn in_environ(env_map: Option<&HashMap<String, String>>) -> bool {
    let prefixes = load_prefixes(env_map);
    let check_pair = |k: &str, v: &str| -> bool {
        if k == "NFUA_AUTOMATION" && !v.is_empty() && v != "0" {
            return true;
        }
        prefixes.iter().any(|p| k.starts_with(p.as_str()))
    };
    match env_map {
        Some(m) => m.iter().any(|(k, v)| check_pair(k, v)),
        None => env::vars().any(|(k, v)| check_pair(&k, &v)),
    }
}

/// Returns `Some(REFUSAL_WORDS)` when started from an automation session, else `None`.
pub fn refusal(env_map: Option<&HashMap<String, String>>) -> Option<&'static str> {
    if in_environ(env_map) {
        Some(REFUSAL_WORDS)
    } else {
        None
    }
}
