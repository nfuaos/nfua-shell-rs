//! Write safety gate: automation sessions are read-only unless EVERY target is a stand-in
//! (private D-Bus session bus, config folder outside real user's `~/.config`, and for XKB
//! writes a hidden X display `:100`+). 1:1 port of `nfua_keybinder/gate.py`.

use std::env;
use std::ffi::CStr;
use std::fs;
use std::path::{Path, PathBuf};

pub fn real_home() -> PathBuf {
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
    // Built-in agent-session prefixes are hashed (see `agent_gate`); the list adds extras.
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

    let mut found: Vec<String> = Vec::new();
    if env::var("NFUA_AUTOMATION")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
    {
        found.push("NFUA_AUTOMATION".into());
    }
    for (k, v) in env::vars() {
        if (!v.is_empty() && prefixes.iter().any(|p| k.starts_with(p.as_str())))
            || nfua_common_rs::agent_gate::is_agent_env_pair(k.as_bytes(), v.as_bytes())
        {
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
    if bus.is_empty() || bus.contains("nonexistent") || bus_is_real(&bus, Path::new(&real_bus)) {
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
        if !matches!(hidden_display_number(&disp), Some(n) if n >= 100) {
            out.push(format!("the X display {disp:?} is not a hidden test screen"));
        }
    }
    out
}

/// The display number of a local `DISPLAY` value, or `None` for anything that is not plainly
/// `:N`, `:N.S`, `unix:N` or `unix:N.S` with decimal digits.
///
/// Socket paths (`/tmp/.X11-unix/X0:100`), host names (`host:100`, `localhost:100`), protocol
/// prefixes (`tcp/host:100`) and other shapes are refused: Xlib and xcb read those in their own
/// ways, so the number after the last colon does not say which server they reach.
pub fn hidden_display_number(disp: &str) -> Option<u32> {
    let rest = disp.strip_prefix("unix").unwrap_or(disp);
    let rest = rest.strip_prefix(':')?;
    let (num, screen) = match rest.split_once('.') {
        Some((n, s)) => (n, Some(s)),
        None => (rest, None),
    };
    let digits = |t: &str| !t.is_empty() && t.len() <= 9 && t.bytes().all(|b| b.is_ascii_digit());
    if !digits(num) || screen.is_some_and(|s| !digits(s)) {
        return None;
    }
    num.parse().ok()
}

/// Whether any address of a D-Bus address list reaches `real_bus`: a plain substring match,
/// `runtime=yes` (the real runtime folder), or a `path=` that resolves to the same socket
/// (`/run/user/1000//bus`, `/run/user/1000/./bus`, symlinks).
fn bus_is_real(addresses: &str, real_bus: &Path) -> bool {
    let real_s = real_bus.to_string_lossy();
    if addresses.contains(real_s.as_ref()) {
        return true;
    }
    let real_canon = realpath_lossy(real_bus);
    addresses.split(';').any(|addr| {
        let params = addr.split_once(':').map(|(_, p)| p).unwrap_or("");
        params.split(',').any(|kv| match kv.split_once('=') {
            Some(("runtime", "yes")) => true,
            Some(("path", p)) => {
                let canon = realpath_lossy(Path::new(p));
                canon == real_canon || canon == real_bus
            }
            _ => false,
        })
    })
}

pub fn writes_allowed(needs_display: bool) -> (bool, String) {
    let found = agent_vars();
    if found.is_empty() {
        return (true, String::new());
    }
    let bad = stand_in_problems(needs_display);
    if !bad.is_empty() {
        return (
            false,
            format!(
                "started from an automation session: Key Binder only reads here ({}); the user makes changes in the window",
                bad.join("; ")
            ),
        );
    }
    (true, String::new())
}
