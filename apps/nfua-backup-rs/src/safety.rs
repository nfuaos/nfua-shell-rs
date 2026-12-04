//! Safety gates and test-harness write fence mirroring `nfua_backup.safety`.
//!
//! - Agent sessions (`CLAUDE*`, `ANTIGRAVITY_*`, `AGY_*`, `NFUA_AUTOMATION`, or
//!   `$NFUA_BACKUP_READONLY`) are strictly read-only: backup, restore, delete,
//!   schedule, target, and cancel are refused; listing, `--plan`, and `--status` work.
//! - Inside a test harness (`NFUA_HIDDEN_DISPLAY`, `NFUA_HARNESS`,
//!   `NFUA_COMMON_RESTART_TEST`, `NFUA_BACKUP_TEST`), every filesystem write MUST land
//!   inside `$NFUA_BACKUP_FENCE`; without `$NFUA_BACKUP_FENCE`, nothing is written.

use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};

use nfua_common_rs::paths;

pub const GATE_TEXT: &str = "Started from an automation session (agent-session variables): Backup and Restore only shows and plans here. To back up, restore or change the schedule, open it yourself.";

const DEFAULT_AGENT_PREFIXES: &[&str] = &["CLAUDE", "ANTIGRAVITY_", "AGY_"];

/// True when running inside a test harness environment.
pub fn in_harness() -> bool {
    const KEYS: &[&str] = &[
        "NFUA_HIDDEN_DISPLAY",
        "NFUA_HARNESS",
        "NFUA_COMMON_RESTART_TEST",
        "NFUA_BACKUP_TEST",
    ];
    KEYS.iter()
        .any(|k| env::var_os(k).is_some_and(|v| !v.is_empty()))
}

/// True when the process environment carries an agent-session marker variable.
pub fn in_agent_session() -> bool {
    if paths::in_automation() {
        return true;
    }
    env::vars().any(|(k, v)| {
        !v.is_empty() && DEFAULT_AGENT_PREFIXES.iter().any(|p| k.starts_with(p))
    })
}

/// Returns `None` when mutations are allowed, or `Some(reason)` when refused.
pub fn gate() -> Option<String> {
    if in_agent_session() {
        return Some(GATE_TEXT.to_string());
    }
    if env::var_os("NFUA_BACKUP_READONLY").is_some_and(|v| !v.is_empty()) {
        return Some("Read-only mode ($NFUA_BACKUP_READONLY): nothing is changed.".to_string());
    }
    None
}

/// Require mutation clearance or return `Err(reason)`.
pub fn require() -> Result<(), String> {
    if let Some(why) = gate() {
        Err(why)
    } else {
        Ok(())
    }
}

/// Resolved canonical `$NFUA_BACKUP_FENCE`, if set.
pub fn fence() -> Option<PathBuf> {
    let raw = env::var_os("NFUA_BACKUP_FENCE")?;
    if raw.is_empty() {
        return None;
    }
    let p = PathBuf::from(raw);
    Some(realpath_lenient(&p))
}

/// Resolve `path` as far as existing ancestors allow, normalizing `.` and `..`.
pub fn realpath_lenient(path: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(path) {
        return c;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = abs.as_path();
    loop {
        if let Ok(canon) = fs::canonicalize(cur) {
            let mut out = canon;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return normalize_lexical(&out);
        }
        match cur.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                match cur.parent() {
                    Some(parent) => cur = parent,
                    None => break,
                }
            }
            None => break,
        }
    }
    normalize_lexical(&abs)
}

/// Pure lexical normalization of `.` and `..`.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(n) => out.push(n),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Enforce the harness write fence on `path`.
pub fn check_write(path: &Path) -> Result<PathBuf, String> {
    if !in_harness() {
        return Ok(path.to_path_buf());
    }
    let Some(f) = fence() else {
        return Err("test harness without $NFUA_BACKUP_FENCE: nothing is written".to_string());
    };
    let real = realpath_lenient(path);
    if real == f || real.starts_with(&f) {
        Ok(path.to_path_buf())
    } else {
        Err(format!("outside the test fence: {}", path.display()))
    }
}
