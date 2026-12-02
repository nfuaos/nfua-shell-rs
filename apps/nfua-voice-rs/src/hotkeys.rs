//! Xfce keyboard shortcut parsing, validation, canonicalization, and human labels
//! mirroring `nfua-voice/hotkeys.py`.

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::process::Command;

pub const CHANNEL: &str = "xfce4-keyboard-shortcuts";
const PREFIXES: &[&str] = &["/commands/custom/", "/xfwm4/custom/"];
const MOD_ORDER: &[&str] = &["Primary", "Shift", "Alt", "Super"];

fn norm_mod(m: &str) -> Option<&'static str> {
    match m.to_ascii_lowercase().as_str() {
        "super" | "mod4" => Some("Super"),
        "primary" | "control" | "ctrl" => Some("Primary"),
        "alt" | "mod1" => Some("Alt"),
        "shift" => Some("Shift"),
        _ => None,
    }
}

fn mod_text(m: &str) -> &'static str {
    match m {
        "Primary" => "Ctrl",
        "Shift" => "Shift",
        "Alt" => "Alt",
        "Super" => "Super",
        _ => "",
    }
}

fn key_text(k: &str) -> Option<&'static str> {
    match k {
        "Scroll_Lock" => Some("Scroll Lock"),
        "Return" => Some("Enter"),
        "KP_0" | "KP_Insert" => Some("Num 0"),
        "KP_Delete" | "KP_Decimal" | "Delete" => Some("Del"),
        "Menu" | "Multi_key" => Some("Menu"),
        "Pause" => Some("Pause"),
        "Insert" => Some("Ins"),
        "space" => Some("Space"),
        "Escape" => Some("Esc"),
        "Print" => Some("PrtSc"),
        _ => None,
    }
}

/// Resolve an X11 keysym name via `libX11.so.6` `XStringToKeysym` (0 = unknown).
/// Returns 1 if `libX11` is unavailable (matches `hotkeys.py`).
pub fn keysym(name: &str) -> u64 {
    let Ok(cstr) = CString::new(name) else {
        return 0;
    };
    unsafe {
        let lib = libc::dlopen(c"libX11.so.6".as_ptr(), libc::RTLD_LAZY);
        if lib.is_null() {
            return 1;
        }
        let sym = libc::dlsym(lib, c"XStringToKeysym".as_ptr());
        if sym.is_null() {
            libc::dlclose(lib);
            return 1;
        }
        type XStringToKeysymFn = unsafe extern "C" fn(*const libc::c_char) -> libc::c_ulong;
        let f: XStringToKeysymFn = std::mem::transmute(sym);
        let ks = f(cstr.as_ptr()) as u64;
        libc::dlclose(lib);
        ks
    }
}

/// Split `"<Super><Shift>h"` into `(["Shift", "Super"], "h")`.
pub fn split(accel: &str) -> Result<(Vec<&'static str>, String), String> {
    let one: String = accel.chars().filter(|c| !c.is_whitespace()).collect();
    let mut rest = one.as_str();
    let mut mods_set: HashSet<&'static str> = HashSet::new();
    while rest.starts_with('<') {
        let Some(end) = rest.find('>') else {
            return Err(format!(
                "{:?} is not a key combination (write it as Xfce does: <Super>h, Scroll_Lock)",
                accel.trim()
            ));
        };
        let raw_mod = &rest[1..end];
        if raw_mod.is_empty() || !raw_mod.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(format!(
                "{:?} is not a key combination (write it as Xfce does: <Super>h, Scroll_Lock)",
                accel.trim()
            ));
        }
        let Some(canon_mod) = norm_mod(raw_mod) else {
            return Err(format!(
                "unknown modifier <{raw_mod}> in {:?} (Super, Primary, Alt, Shift)",
                accel.trim()
            ));
        };
        mods_set.insert(canon_mod);
        rest = &rest[end + 1..];
    }
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(format!(
            "{:?} is not a key combination (write it as Xfce does: <Super>h, Scroll_Lock)",
            accel.trim()
        ));
    }
    let ordered: Vec<&'static str> = MOD_ORDER
        .iter()
        .copied()
        .filter(|m| mods_set.contains(m))
        .collect();
    Ok((ordered, rest.to_string()))
}

/// Canonical comparison spelling (`"<Shift><Super>H"` == `"<Super><Shift>h"`).
pub fn canon(accel: &str) -> Result<String, String> {
    let (mods, key) = split(accel)?;
    let mut s = String::new();
    for m in mods {
        s.push('<');
        s.push_str(m);
        s.push('>');
    }
    if key.len() == 1 {
        s.push_str(&key.to_ascii_lowercase());
    } else {
        s.push_str(&key);
    }
    Ok(s)
}

/// Parse a comma-separated `keys` setting value, validating every keysym.
pub fn parse(text: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in text.split(',') {
        if raw.trim().is_empty() {
            continue;
        }
        let (mods, key) = split(raw)?;
        if keysym(&key) == 0 {
            return Err(format!(
                "unknown key {:?} (an X key name: h, Scroll_Lock, Menu, F9)",
                key
            ));
        }
        let mut accel = String::new();
        for m in mods {
            accel.push('<');
            accel.push_str(m);
            accel.push('>');
        }
        accel.push_str(&key);
        let c = canon(&accel)?;
        if seen.insert(c) {
            out.push(accel);
        }
    }
    Ok(out)
}

/// Human-readable shortcut label: `"<Super>c"` -> `"Super+C"`, `"Menu"` -> `"Menu"`.
pub fn label(accel: &str) -> String {
    let Ok((mods, key)) = split(accel) else {
        return accel.to_string();
    };
    let name = match key_text(&key) {
        Some(t) => t.to_string(),
        None if key.len() == 1 => key.to_ascii_uppercase(),
        None => key.replace('_', " "),
    };
    let mut parts: Vec<String> = mods.iter().map(|m| mod_text(m).to_string()).collect();
    parts.push(name);
    parts.join("+")
}

/// Deduplicated human labels up to `most`.
pub fn labels(accels: &[String], most: usize) -> Vec<String> {
    let mut out = Vec::new();
    for a in accels {
        let t = label(a);
        if !out.contains(&t) {
            out.push(t);
            if out.len() >= most {
                break;
            }
        }
    }
    out
}

/// Read-only inspection of current Xfce shortcuts.
#[allow(dead_code)]
pub fn bound() -> HashMap<String, (String, String)> {
    let mut out = HashMap::new();
    let Ok(r) = Command::new("xfconf-query")
        .args(["-c", CHANNEL, "-l", "-v"])
        .output()
    else {
        return out;
    };
    if !r.status.success() {
        return out;
    }
    let stdout = String::from_utf8_lossy(&r.stdout);
    for line in stdout.lines() {
        let (prop, value) = match line.split_once(' ') {
            Some((p, v)) => (p, v.trim()),
            None => continue,
        };
        for prefix in PREFIXES {
            if let Some(rest) = prop.strip_prefix(prefix) {
                if !rest.contains('/') && rest != "override" {
                    if let Ok(c) = canon(rest) {
                        out.entry(c)
                            .or_insert_with(|| (prop.to_string(), value.to_string()));
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hotkeys_parse_and_label() {
        let parsed = parse("<Super>c, Menu").unwrap();
        assert_eq!(parsed, vec!["<Super>c", "Menu"]);
        assert_eq!(label("<Super>c"), "Super+C");
        assert_eq!(label("Scroll_Lock"), "Scroll Lock");
        assert_eq!(label("<Super>Return"), "Super+Enter");
        assert_eq!(labels(&parsed, 2), vec!["Super+C", "Menu"]);
    }

    #[test]
    fn test_hotkeys_canon_and_validation() {
        assert_eq!(canon("<Shift><Super>H").unwrap(), "<Shift><Super>h");
        assert!(parse("<Bogus>x").is_err());
        assert!(parse("not a key!").is_err());
    }
}
