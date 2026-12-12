//! Automation-session write gate for NFUA Macros & Snippets.
//!
//! 1:1 parity with `nfua_macros/gate.py`:
//! Outside an automation session the user may read and write freely. Inside an automation
//! session, writes and live X11 automation are refused unless every target is a stand-in
//! (a config folder outside the real `~/.config`, a private D-Bus session if set, and for
//! live X11 actions a hidden `:100+` display).

use std::collections::HashMap;
use std::env;
use std::ffi::CStr;
use std::fs;
use std::path::{Path, PathBuf};

fn automation_prefixes(env_map: Option<&HashMap<String, String>>) -> Vec<String> {
    // Built-in agent-session prefixes are hashed (see `agent_gate`); the list adds extras.
    let mut prefixes: Vec<String> = Vec::new();
    let mut candidates = Vec::new();
    let over = match env_map {
        Some(m) => m.get("NFUA_AUTOMATION_FILE").cloned(),
        None => env::var("NFUA_AUTOMATION_FILE").ok(),
    };
    if let Some(p) = over {
        if !p.trim().is_empty() {
            candidates.push(PathBuf::from(p));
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
    prefixes
}

/// Return sorted automation marker variable names present in `env_map` (or process env).
pub fn agent_vars(env_map: Option<&HashMap<String, String>>) -> Vec<String> {
    let prefixes = automation_prefixes(env_map);
    let mut found = Vec::new();
    let check = |k: &str, v: &str, out: &mut Vec<String>| {
        if v.is_empty() {
            return;
        }
        if k == "NFUA_AUTOMATION" && v != "0" {
            out.push(k.to_string());
            return;
        }
        if prefixes.iter().any(|p| k.starts_with(p.as_str()))
            || nfua_common_rs::agent_gate::is_agent_env_pair(k.as_bytes(), v.as_bytes())
        {
            out.push(k.to_string());
        }
    };
    match env_map {
        Some(m) => {
            for (k, v) in m {
                check(k, v, &mut found);
            }
        }
        None => {
            for (k, v) in env::vars() {
                check(&k, &v, &mut found);
            }
        }
    }
    found.sort();
    found
}

fn real_home() -> PathBuf {
    // SAFETY: `getuid` and `getpwuid` are standard POSIX calls; we copy the string immediately.
    unsafe {
        let uid = libc::getuid();
        let pw = libc::getpwuid(uid);
        if !pw.is_null() && !(*pw).pw_dir.is_null() {
            let s = CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned();
            let p = PathBuf::from(s);
            return fs::canonicalize(&p).unwrap_or(p);
        }
    }
    PathBuf::from("/tmp")
}

fn resolve_best(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    // Canonicalize the deepest existing ancestor so symlinks like /var/run -> /run resolve cleanly.
    let mut cur = path;
    let mut tail = Vec::new();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(canon) = fs::canonicalize(parent) {
            let mut out = canon;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        if parent == cur {
            break;
        }
        cur = parent;
    }
    path.to_path_buf()
}

fn is_under(path: &Path, root: &Path) -> bool {
    let p = resolve_best(path);
    let r = resolve_best(root);
    p == r || p.starts_with(&r)
}

fn env_get(env_map: Option<&HashMap<String, String>>, key: &str) -> String {
    match env_map {
        Some(m) => m.get(key).cloned().unwrap_or_default(),
        None => env::var(key).unwrap_or_default(),
    }
}

/// Return list of reasons why targets are not stand-ins (`empty` means safe to write).
pub fn stand_in_problems(
    env_map: Option<&HashMap<String, String>>,
    needs_display: bool,
) -> Vec<String> {
    let mut problems = Vec::new();
    let real_cfg = real_home().join(".config");

    let override_cfg = env_get(env_map, "NFUA_MACROS_CONFIG");
    if !override_cfg.trim().is_empty() {
        let p = PathBuf::from(override_cfg.trim());
        let abs = if p.is_absolute() {
            p
        } else {
            env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(p)
        };
        let parent = abs.parent().unwrap_or_else(|| Path::new("/"));
        if is_under(parent, &real_cfg) {
            problems.push("the config override points inside the real ~/.config".into());
        }
    } else {
        let xdg_cfg = env_get(env_map, "XDG_CONFIG_HOME");
        let cfg_home = if !xdg_cfg.trim().is_empty() {
            PathBuf::from(xdg_cfg.trim())
        } else {
            let home = env_get(env_map, "HOME");
            if !home.trim().is_empty() {
                PathBuf::from(home.trim()).join(".config")
            } else {
                real_cfg.clone()
            }
        };
        if is_under(&cfg_home, &real_cfg) {
            problems.push("the config folder is the real one".into());
        }
    }

    let bus = env_get(env_map, "DBUS_SESSION_BUS_ADDRESS");
    // SAFETY: `getuid` is always safe.
    let uid = unsafe { libc::getuid() };
    let real_bus = format!("/run/user/{uid}/bus");
    if !bus.is_empty() && bus.contains(&real_bus) {
        problems.push("the session bus is the real one".into());
    }

    if needs_display {
        let disp = env_get(env_map, "DISPLAY");
        let num_str = disp
            .rsplit_once(':')
            .map(|(_, r)| r.split('.').next().unwrap_or(""))
            .unwrap_or("");
        let ok_num = num_str.parse::<u32>().map(|n| n >= 100).unwrap_or(false);
        if !ok_num {
            problems.push(format!("the X display {disp:?} is not a hidden test screen"));
        }
    }
    problems
}

/// Return `(allowed, reason)`.
pub fn writes_allowed(
    env_map: Option<&HashMap<String, String>>,
    needs_display: bool,
) -> (bool, String) {
    let found = agent_vars(env_map);
    if found.is_empty() {
        return (true, String::new());
    }
    let bad = stand_in_problems(env_map, needs_display);
    if !bad.is_empty() {
        let top: Vec<&str> = found.iter().take(3).map(String::as_str).collect();
        return (
            false,
            format!(
                "started from an automation session ({}): read-only here ({})",
                top.join(", "),
                bad.join("; ")
            ),
        );
    }
    (true, String::new())
}

/// Export destination check: outside an automation session any path is fine; inside one an
/// export may not land in the real home folder (only in the session's stand-in HOME or
/// elsewhere, e.g. a private temp folder).
pub fn export_target_allowed(
    path: &Path,
    env_map: Option<&HashMap<String, String>>,
) -> Result<(), String> {
    let found = agent_vars(env_map);
    if found.is_empty() {
        return Ok(());
    }
    let real = real_home();
    if !is_under(path, &real) {
        return Ok(());
    }
    let home = env_get(env_map, "HOME");
    let home = home.trim();
    if !home.is_empty() {
        // A stand-in HOME (even one nested inside the real home) may receive exports.
        let stand_in = PathBuf::from(home);
        if resolve_best(&stand_in) != resolve_best(&real) && is_under(path, &stand_in) {
            return Ok(());
        }
    }
    Err(format!(
        "started from an automation session ({}): exports into the real home folder are refused",
        found.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
    ))
}

/// Return `Err(reason)` when writes are refused in the current session.
pub fn require_write(
    env_map: Option<&HashMap<String, String>>,
    needs_display: bool,
) -> Result<(), String> {
    let (ok, why) = writes_allowed(env_map, needs_display);
    if ok {
        Ok(())
    } else {
        Err(why)
    }
}

#[cfg(test)]
mod export_gate_tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn automation_sessions_cannot_export_into_the_real_home() {
        let real = real_home();
        let in_real = real.join("nfua-macros-export.json");
        // Normal user session: anything goes.
        assert!(export_target_allowed(&in_real, Some(&env(&[]))).is_ok());
        // Automation session with the real HOME: refused inside it, fine in /tmp.
        let e = env(&[("NFUA_AUTOMATION", "1"), ("HOME", real.to_str().unwrap_or("/"))]);
        assert!(export_target_allowed(&in_real, Some(&e)).is_err());
        assert!(export_target_allowed(Path::new("/tmp/x/export.json"), Some(&e)).is_ok());
        // Automation session with a stand-in HOME nested in the real home: only that folder.
        let stand_in = real.join(".cache/nfua-macros-stand-in-home");
        let e2 = env(&[("NFUA_AUTOMATION", "1"), ("HOME", stand_in.to_str().unwrap_or("/"))]);
        assert!(export_target_allowed(&stand_in.join("e.json"), Some(&e2)).is_ok());
        assert!(export_target_allowed(&in_real, Some(&e2)).is_err());
    }
}
