//! Agent-session gate for external app launches, settings writes, and real history.
//! Mirrors `nfua_bench/safety.py` + `nfua_common/automation.py` (reads prefix list from data file).

use nfua_common_rs::i18n;
use std::collections::HashMap;
use std::env;
use std::ffi::CStr;
use std::fs;
use std::path::{Path, PathBuf};

fn load_automation_meta() -> (Vec<String>, String) {
    let mut prefixes: Vec<String> = Vec::new();
    let mut label = String::from("agent session");

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(over) = env::var("NFUA_AUTOMATION_FILE") {
        if !over.is_empty() {
            candidates.push(PathBuf::from(over));
        }
    }
    if let Ok(common) = env::var("NFUA_COMMON") {
        if !common.is_empty() {
            candidates.push(PathBuf::from(common).join("nfua_common/data/automation.txt"));
        }
    }
    candidates.push(PathBuf::from("/usr/share/nfua/automation.txt"));
    candidates.push(PathBuf::from(
        "/usr/lib/python3/dist-packages/nfua_common/data/automation.txt",
    ));

    for cand in candidates {
        if let Ok(text) = fs::read_to_string(&cand) {
            for line in text.lines() {
                let body = line.split('#').next().unwrap_or("").trim();
                if let Some(rest) = body.strip_prefix("prefix ") {
                    let p = rest.trim();
                    if !p.is_empty() && !prefixes.iter().any(|x| x == p) {
                        prefixes.push(p.to_string());
                    }
                } else if let Some(rest) = body.strip_prefix("label ") {
                    let l = rest.trim();
                    if !l.is_empty() {
                        label = l.to_string();
                    }
                }
            }
            if !prefixes.is_empty() {
                break;
            }
        }
    }

    // The built-in agent-session prefixes are matched by hash in `agent_gate` (always on).
    (prefixes, label)
}

pub fn gate_message(keys: &[String]) -> String {
    let (_, label) = load_automation_meta();
    if !keys.is_empty() {
        format!(
            "Started from an {label} ({}): external apps are not launched and live settings are read-only here.",
            keys.join(", ")
        )
    } else {
        format!(
            "Started from an {label}: external apps are not launched and live settings are read-only here."
        )
    }
}

pub fn dry_run_message(label: &str, cmd: &str) -> String {
    let (_, auto_lbl) = load_automation_meta();
    let auto_loc = i18n::tr_dyn(&auto_lbl);
    let mut chars = auto_loc.chars();
    let cap = match chars.next() {
        Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
        None => i18n::tr("Agent session").to_string(),
    };
    format!("{cap}: {label} ({cmd}).")
}

pub fn is_marker_key(key: &str) -> bool {
    let (prefixes, _) = load_automation_meta();
    key == "NFUA_AUTOMATION"
        || key == nfua_common_rs::agent_gate::READONLY_VAR
        || nfua_common_rs::agent_gate::is_agent_env_key(key.as_bytes())
        || prefixes.iter().any(|p| key.starts_with(p.as_str()))
}

fn marker_keys_in_map(env_map: &HashMap<String, String>) -> Vec<String> {
    let mut found: Vec<String> = env_map
        .keys()
        .filter(|k| is_marker_key(k))
        .filter(|k| {
            if k.as_str() == "NFUA_AUTOMATION" || k.as_str() == nfua_common_rs::agent_gate::READONLY_VAR {
                env_map
                    .get(*k)
                    .map(|v| !v.is_empty() && v != "0")
                    .unwrap_or(false)
            } else {
                true
            }
        })
        .cloned()
        .collect();
    found.sort();
    found
}

pub fn gate_env(env_map: &HashMap<String, String>) -> Option<String> {
    let keys = marker_keys_in_map(env_map);
    if !keys.is_empty() {
        return Some(gate_message(&keys));
    }
    if env_map
        .get("NFUA_BENCH_READONLY")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return Some(i18n::tr("Read-only mode ($NFUA_BENCH_READONLY): nothing is changed.").to_string());
    }
    None
}

pub fn gate() -> Option<String> {
    let env_map: HashMap<String, String> = env::vars().collect();
    gate_env(&env_map)
}

pub fn real_home() -> PathBuf {
    // SAFETY: `getpwuid(getuid())` is standard POSIX lookup for the current real user.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() && !(*pw).pw_dir.is_null() {
            let s = CStr::from_ptr((*pw).pw_dir).to_string_lossy();
            if !s.is_empty() {
                let p = PathBuf::from(s.as_ref());
                return fs::canonicalize(&p).unwrap_or(p);
            }
        }
    }
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

pub fn can_save_history_env(history_path: &Path, env_map: &HashMap<String, String>) -> bool {
    if gate_env(env_map).is_none() {
        return true;
    }
    let real = real_home();
    let abs_hp = if history_path.is_absolute() {
        history_path.to_path_buf()
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(history_path)
    };
    let hp = fs::canonicalize(&abs_hp).unwrap_or_else(|_| {
        abs_hp
            .parent()
            .and_then(|p| fs::canonicalize(p).ok())
            .map(|p| {
                if let Some(name) = abs_hp.file_name() {
                    p.join(name)
                } else {
                    p
                }
            })
            .unwrap_or(abs_hp)
    });

    if !hp.starts_with(&real) {
        return true;
    }
    let cache = real.join(".cache");
    if let Ok(rel) = hp.strip_prefix(&cache) {
        if let Some(first) = rel.components().next() {
            if first
                .as_os_str()
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains("test")
            {
                return true;
            }
        }
    }
    false
}

pub fn can_save_history(history_path: &Path) -> bool {
    let env_map: HashMap<String, String> = env::vars().collect();
    can_save_history_env(history_path, &env_map)
}

/// Fail-closed check of `/proc/<pid>/environ` for Unix socket callers.
pub fn gate_pid(pid: u32) -> Option<String> {
    if pid == 0 {
        return Some(
            i18n::tr("Could not tell who asked (missing process id): nothing is changed.").into(),
        );
    }
    let raw = match fs::read(format!("/proc/{pid}/environ")) {
        Ok(b) => b,
        Err(_) => {
            return Some(format!(
                "Could not tell who asked (process {pid}): nothing is changed."
            ));
        }
    };
    let (prefixes, _) = load_automation_meta();
    let mut found: Vec<String> = Vec::new();
    for entry in raw.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let key_bytes = entry.split(|&b| b == b'=').next().unwrap_or(entry);
        let value = entry.get(key_bytes.len() + 1..).unwrap_or(b"");
        let key = String::from_utf8_lossy(key_bytes).into_owned();
        if key == "NFUA_AUTOMATION"
            || nfua_common_rs::agent_gate::is_agent_env_key(key_bytes)
            || nfua_common_rs::agent_gate::is_agent_env_pair(key_bytes, value)
            || prefixes.iter().any(|p| key.starts_with(p.as_str()))
        {
            found.push(key);
        }
    }
    found.sort();
    if !found.is_empty() {
        Some(gate_message(&found))
    } else {
        None
    }
}
