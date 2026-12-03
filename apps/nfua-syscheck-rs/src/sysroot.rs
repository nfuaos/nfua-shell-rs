//! Sysfs/procfs/etc root helper honoring `$NFUA_SYSCHECK_ROOT` (or `$NFUA_SYSROOT`) for deterministic read-only tests.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub const ENV_SYSROOT: &str = "NFUA_SYSROOT";
/// App-specific override; wins over `$NFUA_SYSROOT`.
pub const ENV_SYSCHECK_ROOT: &str = "NFUA_SYSCHECK_ROOT";

pub fn root_from_env(env_map: Option<&HashMap<String, String>>) -> String {
    let get = |key: &str| match env_map {
        Some(m) => m.get(key).cloned().unwrap_or_default(),
        None => env::var(key).unwrap_or_default(),
    };
    let own = get(ENV_SYSCHECK_ROOT);
    let val = if own.trim().is_empty() {
        get(ENV_SYSROOT)
    } else {
        own
    };
    let trimmed = val.trim();
    if trimmed.is_empty() || trimmed == "/" {
        String::new()
    } else {
        trimmed.trim_end_matches('/').to_string()
    }
}

pub fn root() -> String {
    root_from_env(None)
}

pub fn is_mocked() -> bool {
    !root().is_empty()
}

pub fn path(abs_path: &str) -> PathBuf {
    let r = root();
    if r.is_empty() {
        PathBuf::from(abs_path)
    } else {
        PathBuf::from(format!("{}/{}", r, abs_path.trim_start_matches('/')))
    }
}

pub fn read_text(abs_path: &str) -> Option<String> {
    let bytes = fs::read(path(abs_path)).ok()?;
    Some(String::from_utf8_lossy(&bytes).trim().to_string())
}

pub fn read_bytes(abs_path: &str) -> Option<Vec<u8>> {
    fs::read(path(abs_path)).ok()
}

pub fn listdir(abs_path: &str) -> Vec<String> {
    let Ok(rd) = fs::read_dir(path(abs_path)) else {
        return Vec::new();
    };
    let mut out: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    out.sort();
    out
}

pub fn exists(abs_path: &str) -> bool {
    path(abs_path).exists()
}

pub fn is_dir(abs_path: &str) -> bool {
    path(abs_path).is_dir()
}

pub fn readlink(abs_path: &str) -> String {
    fs::read_link(path(abs_path))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Resolve symlinks within `$NFUA_SYSROOT` (if set) and return the sysroot-relative path.
pub fn realpath_under_sysroot(abs_path: &str) -> String {
    let r = root();
    let target = path(abs_path);
    let real = fs::canonicalize(&target).unwrap_or(target);
    let real_str = real.to_string_lossy().into_owned();
    if r.is_empty() {
        return real_str;
    }
    let real_root = fs::canonicalize(Path::new(&r)).unwrap_or_else(|_| PathBuf::from(&r));
    let root_str = real_root.to_string_lossy();
    let root_trim = root_str.trim_end_matches('/');
    if real_str == root_trim {
        return "/".to_string();
    }
    let prefix = format!("{root_trim}/");
    if let Some(rest) = real_str.strip_prefix(&prefix) {
        format!("/{rest}")
    } else {
        real_str
    }
}
