//! Safety gates and test-harness write fencing matching `nfua_import/safety.py`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub const GATE_TEXT: &str = "Started from an agent session (agent-session variables): Import photos and videos only looks and plans here. To import, open it yourself.";

pub fn in_harness() -> bool {
    ["NFUA_HIDDEN_DISPLAY", "NFUA_HARNESS", "NFUA_COMMON_RESTART_TEST", "NFUA_IMPORT_TEST"]
        .iter()
        .any(|k| env::var(k).map(|v| !v.is_empty()).unwrap_or(false))
}

pub fn in_automation() -> bool {
    if env::var("NFUA_AUTOMATION")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
    {
        return true;
    }
    // Built-in agent-session prefixes are hashed (see `agent_gate`); the list adds extras.
    if nfua_common_rs::agent_gate::current_env_is_agent() {
        return true;
    }
    let mut prefixes: Vec<String> = Vec::new();
    let mut candidates = Vec::new();
    if let Ok(over) = env::var("NFUA_AUTOMATION_FILE") {
        if !over.is_empty() {
            candidates.push(PathBuf::from(over));
        }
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
    env::vars().any(|(k, v)| !v.is_empty() && prefixes.iter().any(|p| k.starts_with(p.as_str())))
}

pub fn gate() -> Option<String> {
    if in_automation() {
        return Some(GATE_TEXT.to_string());
    }
    if env::var("NFUA_IMPORT_READONLY")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return Some("Read-only mode ($NFUA_IMPORT_READONLY): nothing is changed.".to_string());
    }
    None
}

pub fn require() -> Result<(), String> {
    if let Some(why) = gate() {
        return Err(why);
    }
    Ok(())
}

pub fn fence() -> Option<PathBuf> {
    let raw = env::var("NFUA_IMPORT_FENCE").ok().filter(|v| !v.is_empty())?;
    let p = PathBuf::from(&raw);
    Some(resolve_realpath(&p))
}

/// Resolve a path like Python's `os.path.realpath`, even when leaf segments do not yet exist.
pub fn resolve_realpath(path: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(path) {
        return c;
    }
    let mut missing = Vec::new();
    let mut cur = path.to_path_buf();
    loop {
        if let Ok(c) = fs::canonicalize(&cur) {
            let mut out = c;
            for part in missing.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        match cur.file_name().map(|s| s.to_os_string()) {
            Some(name) => {
                missing.push(name);
                if !cur.pop() {
                    break;
                }
            }
            None => break,
        }
    }
    path.to_path_buf()
}

pub fn check_write(path: &Path) -> Result<PathBuf, String> {
    if !in_harness() {
        return Ok(path.to_path_buf());
    }
    let Some(f) = fence() else {
        return Err("test harness without $NFUA_IMPORT_FENCE: nothing is written".to_string());
    };
    let real = resolve_realpath(path);
    if real != f && !real.starts_with(&f) {
        return Err(format!("outside the test fence: {}", path.display()));
    }
    Ok(path.to_path_buf())
}
