//! NFUA program name resolution and optional legacy-names table reading.
//! Zero hardcoded proprietary names; reads optional legacy-names.txt if present on disk.

use nfua_common_rs::paths::{self, XdgKind};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Default)]
struct LegacyTable {
    new_to_old: HashMap<String, Vec<String>>,
    old_to_new: HashMap<String, String>,
}

fn parse_legacy_text(text: &str) -> LegacyTable {
    let mut t = LegacyTable::default();
    for line in text.lines() {
        let body = line.split('#').next().unwrap_or("").trim();
        if body.is_empty() {
            continue;
        }
        let parts: Vec<&str> = body.split_whitespace().collect();
        if parts.len() >= 3 && (parts[0] == "name" || parts[0] == "folder") {
            let new_name = parts[1].to_string();
            for &old in &parts[2..] {
                let entry = t.new_to_old.entry(new_name.clone()).or_default();
                if !entry.iter().any(|x| x == old) {
                    entry.push(old.to_string());
                }
                t.old_to_new.insert(old.to_string(), new_name.clone());
            }
        }
    }
    t
}

fn candidate_apps_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(d) = env::var("NFUA_APPS_DIR") {
        if !d.is_empty() {
            dirs.push(PathBuf::from(d));
        }
    }
    dirs.push(paths::xdg_base(XdgKind::Data).join(paths::ROOT));
    dirs.push(PathBuf::from("/usr/share/nfua"));
    dirs.push(PathBuf::from("/usr/lib/nfua"));
    dirs
}

fn load_legacy() -> LegacyTable {
    if let Ok(p) = env::var("NFUA_LEGACY_NAMES_FILE") {
        if let Ok(txt) = fs::read_to_string(p) {
            return parse_legacy_text(&txt);
        }
    }
    for base in candidate_apps_dirs() {
        let cand = base.join("nfua-shell").join("legacy-names.txt");
        if let Ok(txt) = fs::read_to_string(&cand) {
            return parse_legacy_text(&txt);
        }
    }
    LegacyTable::default()
}

fn table() -> &'static LegacyTable {
    static TABLE: OnceLock<LegacyTable> = OnceLock::new();
    TABLE.get_or_init(load_legacy)
}

pub fn shell_dir() -> Option<PathBuf> {
    for base in candidate_apps_dirs() {
        let p = base.join("nfua-shell");
        if p.join("apps.toml").is_file() {
            return Some(p);
        }
    }
    None
}

pub fn aliases(new_name: &str) -> Vec<String> {
    let mut out = vec![new_name.to_string()];
    if let Some(olds) = table().new_to_old.get(new_name) {
        for o in olds {
            if !out.contains(o) {
                out.push(o.clone());
            }
        }
    }
    out
}

pub fn canonical(name: &str) -> String {
    table()
        .old_to_new
        .get(name)
        .cloned()
        .unwrap_or_else(|| name.to_string())
}

fn is_executable(p: &Path) -> bool {
    fs::metadata(p)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

fn bin_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = env::var("PATH")
        .unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into())
        .split(':')
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    if let Ok(home) = env::var("HOME") {
        let local = PathBuf::from(home).join(".local/bin");
        if !dirs.contains(&local) {
            dirs.push(local);
        }
    }
    dirs
}

pub fn which_bin(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return if is_executable(&p) { Some(p) } else { None };
    }
    for d in bin_dirs() {
        let p = d.join(name);
        if is_executable(&p) {
            return Some(p);
        }
    }
    None
}

/// Returns `(path_or_none, how)` for NFUA program `new_name`.
pub fn command(new_name: &str) -> (Option<String>, String) {
    let dirs = bin_dirs();
    for alias in aliases(new_name) {
        if alias.contains('/') {
            continue;
        }
        for d in &dirs {
            let p = d.join(&alias);
            if is_executable(&p) {
                let how = if alias == new_name {
                    "own lookup".to_string()
                } else {
                    "own lookup: older name until its rename".to_string()
                };
                return (Some(p.to_string_lossy().into_owned()), how);
            }
        }
    }
    (None, "not installed".to_string())
}

#[cfg(test)]
mod root_tests {
    use super::*;

    /// Only NFUA data roots may be searched, never a folder right below the user's home.
    #[test]
    fn search_roots_stay_inside_nfua_folders() {
        if std::env::var_os("NFUA_APPS_DIR").is_some() {
            return;
        }
        let user = paths::xdg_base(paths::XdgKind::Data).join(paths::ROOT);
        let dirs = candidate_apps_dirs();
        assert!(dirs.iter().any(|d| d.starts_with(&user)));
        for d in dirs {
            assert!(
                d.starts_with(&user) || d.starts_with("/usr"),
                "unexpected root {}",
                d.display()
            );
        }
    }
}
