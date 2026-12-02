//! Write safety gate: automation sessions are read-only unless EVERY target is a stand-in
//! (private D-Bus session bus, config folder outside real user's `~/.config`, and for XKB
//! writes a hidden X display `:100`+). 1:1 port of `nfua_keybinder/gate.py`.

use std::env;
use std::ffi::CStr;
use std::fs;
use std::path::{Path, PathBuf};

fn real_home() -> PathBuf {
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() && !(*pw).pw_dir.is_null() {
            let s = CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned();
            if !s.is_empty() {
                return PathBuf::from(s);
            }
        }
    }
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

fn realpath_lossy(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

pub fn agent_vars() -> Vec<String> {
    let mut prefixes: Vec<String> = vec!["CLAUDE".into(), "ANTIGRAVITY_".into()];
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

    let mut found: Vec<String> = Vec::new();
    if env::var("NFUA_AUTOMATION")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
    {
        found.push("NFUA_AUTOMATION".into());
    }
    for (k, v) in env::vars() {
        if !v.is_empty() && prefixes.iter().any(|p| k.starts_with(p.as_str())) {
            found.push(k);
        }
    }
    found.sort();
    found.dedup();
    found
}

pub fn stand_in_problems(needs_display: bool) -> Vec<String> {
    let mut out = Vec::new();
    let uid = unsafe { libc::getuid() };
    let bus = env::var("DBUS_SESSION_BUS_ADDRESS").unwrap_or_default();
    let real_bus = format!("/run/user/{uid}/bus");
    if bus.is_empty() || bus.contains(&real_bus) || bus.contains("nonexistent") {
        out.push("the session bus is the real one (or none)".into());
    }

    let cfg_path = env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(real_home)
                .join(".config")
        });
    let real_cfg = realpath_lossy(&real_home().join(".config"));
    if realpath_lossy(&cfg_path) == real_cfg {
        out.push("the config folder is the real one".into());
    }

    if needs_display {
        let disp = env::var("DISPLAY").unwrap_or_default();
        let num = disp
            .rsplit_once(':')
            .map(|(_, r)| r.split('.').next().unwrap_or(""))
            .unwrap_or("");
        let ok_num = num.parse::<u32>().map(|n| n >= 100).unwrap_or(false);
        if !ok_num {
            out.push(format!("the X display {disp:?} is not a hidden test screen"));
        }
    }
    out
}

pub fn writes_allowed(needs_display: bool) -> (bool, String) {
    let found = agent_vars();
    if found.is_empty() {
        return (true, String::new());
    }
    let bad = stand_in_problems(needs_display);
    if !bad.is_empty() {
        let head: Vec<&str> = found.iter().take(3).map(String::as_str).collect();
        return (
            false,
            format!(
                "started from an automation session ({}): Key Binder only reads here ({}); the user makes changes in the window",
                head.join(", "),
                bad.join("; ")
            ),
        );
    }
    (true, String::new())
}
