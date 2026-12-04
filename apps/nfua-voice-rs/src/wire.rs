//! App identity, XDG paths, automation safety gates, keyboard layout / language detection,
//! and shell command lookup mirroring `nfua-voice/wire.py`.

use nfua_common_rs::paths;
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const APP: &str = "nfua-voice";
pub const FILES: &str = "voice";
pub const DICTATE: &str = "nfua-dictate";
pub const ENV: &str = "NFUA_VOICE_";

/// Keyboard layout code -> Whisper language code.
pub fn layout_to_lang(layout: &str) -> Option<&'static str> {
    match layout.trim().to_ascii_lowercase().as_str() {
        "us" | "gb" => Some("en"),
        "ua" => Some("uk"),
        "de" => Some("de"),
        "pl" => Some("pl"),
        "fr" => Some("fr"),
        "es" => Some("es"),
        "it" => Some("it"),
        "cz" => Some("cs"),
        "pt" => Some("pt"),
        "nl" => Some("nl"),
        _ => None,
    }
}

/// Read `$NFUA_VOICE_<NAME>`.
pub fn env_var(name: &str) -> Option<String> {
    env::var(format!("{ENV}{name}")).ok()
}

pub fn env_or(name: &str, default: &str) -> String {
    env_var(name).unwrap_or_else(|| default.to_string())
}

/// Dynamic automation prefix loader honoring `$NFUA_AUTOMATION_FILE`, `$NFUA_COMMON`,
/// and system `automation.txt` (zero hardcoded brand strings).
fn automation_prefixes_and_label() -> (Vec<String>, String) {
    let mut prefixes = Vec::new();
    let mut label = String::from("agent session");
    let mut candidates = Vec::new();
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
                    if !p.is_empty() {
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
    (prefixes, label)
}

/// True when running inside an automated agent session.
pub fn in_automation() -> bool {
    if paths::in_automation() {
        return true;
    }
    let (prefixes, _) = automation_prefixes_and_label();
    env::vars().any(|(k, v)| !v.is_empty() && prefixes.iter().any(|p| k.starts_with(p.as_str())))
}

/// Human label for an automation session.
pub fn automation_label() -> String {
    automation_prefixes_and_label().1
}

/// True when running inside a test harness.
pub fn in_harness() -> bool {
    paths::in_test()
}

/// False inside an automation session or test harness unless `NFUA_VOICE_CONFIG_TEST` is set.
pub fn may_write() -> bool {
    if in_automation() || in_harness() {
        return env_var("CONFIG_TEST")
            .map(|v| !v.is_empty() && v != "0")
            .unwrap_or(false);
    }
    true
}

/// True whenever side-effecting actions must be forced into dry-run mode.
pub fn forced_dry_run() -> bool {
    env_var("DRY_RUN").as_deref() == Some("1")
        || in_automation()
        || in_harness()
        || env::var("NFUA_RESTART_TEST")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
}

pub fn home_dir() -> PathBuf {
    paths::home_dir()
}

pub fn runtime_dir() -> PathBuf {
    env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", paths::real_uid())))
}

pub fn sock_path() -> PathBuf {
    if let Some(s) = env_var("SOCK").filter(|s| !s.is_empty()) {
        return PathBuf::from(s);
    }
    runtime_dir().join(format!("{APP}.sock"))
}

pub fn config_dir() -> PathBuf {
    paths::config_dir(FILES).unwrap_or_else(|_| {
        paths::xdg_base(paths::XdgKind::Config)
            .join("nfua")
            .join(FILES)
    })
}

pub fn log_path() -> PathBuf {
    paths::cache_dir(FILES)
        .unwrap_or_else(|_| {
            paths::xdg_base(paths::XdgKind::Cache)
                .join("nfua")
                .join(FILES)
        })
        .join("voice.log")
}

/// Find an executable in `$PATH` or `~/.local/bin`.
pub fn find_command(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return if is_executable(&p) { Some(p) } else { None };
    }
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let cand = dir.join(name);
            if is_executable(&cand) {
                return Some(cand);
            }
        }
    }
    let local = home_dir().join(".local/bin").join(name);
    if is_executable(&local) {
        return Some(local);
    }
    None
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(p)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

/// Command path for an NFUA shell app (falls back to `~/.local/bin/<name>` for dry runs).
pub fn program(name: &str) -> String {
    if let Some(p) = find_command(name) {
        return p.to_string_lossy().into_owned();
    }
    home_dir()
        .join(".local/bin")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

/// Query active XKB group index (0-based) via `libX11.so.6` `XkbGetState`.
pub fn xkb_active_group() -> Option<usize> {
    if env::var("DISPLAY").unwrap_or_default().is_empty() {
        return None;
    }
    unsafe {
        let lib = libc::dlopen(c"libX11.so.6".as_ptr(), libc::RTLD_LAZY);
        if lib.is_null() {
            return None;
        }
        type XOpenDisplayFn = unsafe extern "C" fn(*const libc::c_char) -> *mut libc::c_void;
        type XCloseDisplayFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
        type XkbGetStateFn =
            unsafe extern "C" fn(*mut libc::c_void, libc::c_uint, *mut u8) -> libc::c_int;

        let open_sym = libc::dlsym(lib, c"XOpenDisplay".as_ptr());
        let close_sym = libc::dlsym(lib, c"XCloseDisplay".as_ptr());
        let get_sym = libc::dlsym(lib, c"XkbGetState".as_ptr());
        if open_sym.is_null() || close_sym.is_null() || get_sym.is_null() {
            libc::dlclose(lib);
            return None;
        }
        let xopen: XOpenDisplayFn = std::mem::transmute(open_sym);
        let xclose: XCloseDisplayFn = std::mem::transmute(close_sym);
        let xkb_get: XkbGetStateFn = std::mem::transmute(get_sym);

        let dpy = xopen(std::ptr::null());
        if dpy.is_null() {
            libc::dlclose(lib);
            return None;
        }
        let mut state = [0u8; 32];
        let rc = xkb_get(dpy, 0x100, state.as_mut_ptr());
        xclose(dpy);
        libc::dlclose(lib);
        if rc == 0 {
            Some(state[0] as usize)
        } else {
            None
        }
    }
}

/// Lock the active XKB group index via `libX11.so.6` `XkbLockGroup`.
pub fn xkb_lock_group(group: Option<usize>, count: usize) -> Result<(), String> {
    if env::var("DISPLAY").unwrap_or_default().is_empty() {
        return Err("No display".into());
    }
    unsafe {
        let lib = libc::dlopen(c"libX11.so.6".as_ptr(), libc::RTLD_LAZY);
        if lib.is_null() {
            return Err("libX11 not available".into());
        }
        type XOpenDisplayFn = unsafe extern "C" fn(*const libc::c_char) -> *mut libc::c_void;
        type XCloseDisplayFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
        type XSyncFn = unsafe extern "C" fn(*mut libc::c_void, libc::c_int) -> libc::c_int;
        type XkbGetStateFn =
            unsafe extern "C" fn(*mut libc::c_void, libc::c_uint, *mut u8) -> libc::c_int;
        type XkbLockGroupFn =
            unsafe extern "C" fn(*mut libc::c_void, libc::c_uint, libc::c_uint) -> libc::c_int;

        let open_sym = libc::dlsym(lib, c"XOpenDisplay".as_ptr());
        let close_sym = libc::dlsym(lib, c"XCloseDisplay".as_ptr());
        let sync_sym = libc::dlsym(lib, c"XSync".as_ptr());
        let get_sym = libc::dlsym(lib, c"XkbGetState".as_ptr());
        let lock_sym = libc::dlsym(lib, c"XkbLockGroup".as_ptr());
        if open_sym.is_null()
            || close_sym.is_null()
            || sync_sym.is_null()
            || get_sym.is_null()
            || lock_sym.is_null()
        {
            libc::dlclose(lib);
            return Err("XKB functions unavailable".into());
        }
        let xopen: XOpenDisplayFn = std::mem::transmute(open_sym);
        let xclose: XCloseDisplayFn = std::mem::transmute(close_sym);
        let xsync: XSyncFn = std::mem::transmute(sync_sym);
        let xkb_get: XkbGetStateFn = std::mem::transmute(get_sym);
        let xkb_lock: XkbLockGroupFn = std::mem::transmute(lock_sym);

        let dpy = xopen(std::ptr::null());
        if dpy.is_null() {
            libc::dlclose(lib);
            return Err("No display".into());
        }
        let target = match group {
            Some(g) => g,
            None => {
                let mut state = [0u8; 32];
                let _ = xkb_get(dpy, 0x100, state.as_mut_ptr());
                ((state[0] as usize) + 1) % count.max(1)
            }
        };
        let _ = xkb_lock(dpy, 0x100, target as libc::c_uint);
        let _ = xsync(dpy, 0);
        xclose(dpy);
        libc::dlclose(lib);
        Ok(())
    }
}

/// Return `(layout_codes, active_index)`. Honors `$NFUA_VOICE_LAYOUT` (`"ua"` or `"us,ua:1"`).
pub fn layouts_now() -> (Vec<String>, Option<usize>) {
    if let Some(given) = env_var("LAYOUT").filter(|s| !s.is_empty()) {
        let (names_part, idx_part) = match given.split_once(':') {
            Some((a, b)) => (a, Some(b)),
            None => (given.as_str(), None),
        };
        let names: Vec<String> = names_part
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let idx = match idx_part {
            Some(s) if !s.is_empty() => s.parse::<usize>().ok(),
            _ => {
                if names.len() == 1 {
                    Some(0)
                } else {
                    None
                }
            }
        };
        return (names, idx);
    }
    if env::var("DISPLAY").unwrap_or_default().is_empty() {
        return (Vec::new(), None);
    }
    let out = match Command::new("setxkbmap").arg("-query").output() {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => return (Vec::new(), None),
    };
    let names: Vec<String> = out
        .lines()
        .find_map(|ln| ln.strip_prefix("layout:"))
        .map(|rest| {
            rest.trim()
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let idx = xkb_active_group();
    (names, idx)
}

/// Return `(language_for_whisper, allowed_languages)` mirroring `wire.language_now`.
pub fn language_now(setting: Option<&str>) -> (Option<String>, Option<Vec<String>>) {
    let raw = match setting {
        Some(s) => s.to_string(),
        None => env_or("LANG", "layout"),
    };
    let setting = raw.trim().to_ascii_lowercase();
    if setting != "layout" && setting != "auto" && !setting.is_empty() {
        return (Some(setting), None);
    }
    let (names, idx) = layouts_now();
    let mut allowed_set = BTreeSet::new();
    for n in &names {
        if let Some(code) = layout_to_lang(n) {
            allowed_set.insert(code.to_string());
        }
    }
    let allowed = if allowed_set.is_empty() {
        None
    } else {
        Some(allowed_set.into_iter().collect::<Vec<_>>())
    };
    if setting == "layout" {
        if let Some(i) = idx {
            if let Some(name) = names.get(i) {
                if let Some(code) = layout_to_lang(name) {
                    return (Some(code.to_string()), allowed);
                }
            }
        }
    }
    (None, allowed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_layout_language_mapping() {
        assert_eq!(layout_to_lang("us"), Some("en"));
        assert_eq!(layout_to_lang("ua"), Some("uk"));
        assert_eq!(layout_to_lang("de"), Some("de"));
        assert_eq!(layout_to_lang("xx"), None);
        // Zero-Russian rule: a Russian layout never selects a Russian speech model.
        assert_eq!(layout_to_lang("ru"), None);
    }
}
