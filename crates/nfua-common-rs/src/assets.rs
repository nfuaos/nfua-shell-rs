//! Icon-slot PNG resolution mirroring `nfua_common.assets` (`icons.json` +
//! source roots + icon-theme PNG lookup).

use crate::config::{self, FileSig};
use crate::paths::{self, XdgKind};
use serde_json::Value;
use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};

const USER_ENV: &str = "NFUA_ICONS_FILE";
const ROOTS_ENV: &str = "NFUA_ASSETS_DIR";
const USER_FORMAT: i64 = 1;
const PNG_SIZES: &[u32] = &[16, 20, 24, 32, 40, 48, 64, 96, 128, 192, 256];

/// A single user-assigned slot entry from `icons.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotChoice {
    pub source: String,
    pub tint: Option<bool>,
}

/// Resolved PNG icon file on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPng {
    pub path: PathBuf,
    pub tint: bool,
}

/// Path to the user's icon choices file (`$NFUA_ICONS_FILE` or `~/.config/nfua/shell/icons.json`).
pub fn icons_file() -> PathBuf {
    env::var_os(USER_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::shell_file("icons.json"))
}

/// Ordered asset source root directories (`$NFUA_ASSETS_DIR`, `~/.local/share/nfua/assets`,
/// `/usr/local/share/nfua/assets`, `/usr/share/nfua/assets`).
pub fn source_roots() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(raw) = env::var(ROOTS_ENV) {
        for part in raw.split(':') {
            if !part.is_empty() {
                out.push(expand_tilde(part));
            }
        }
    }
    if let Ok(user_assets) = paths::app_dir(XdgKind::Data, "assets") {
        out.push(user_assets);
    }
    out.push(PathBuf::from("/usr/local/share/nfua/assets"));
    out.push(PathBuf::from("/usr/share/nfua/assets"));
    out
}

fn expand_tilde(s: &str) -> PathBuf {
    if let Some(rest) = s.strip_prefix("~/") {
        paths::home_dir().join(rest)
    } else if s == "~" {
        paths::home_dir()
    } else {
        PathBuf::from(s)
    }
}

/// Read user slot choices from an explicit `icons.json` path.
pub fn read_user_choices(path: &Path) -> HashMap<String, SlotChoice> {
    let mut out = HashMap::new();
    let map = config::read(path);
    if map.get("format").and_then(Value::as_i64) != Some(USER_FORMAT) {
        return out;
    }
    let Some(slots) = map.get("slots").and_then(Value::as_object) else {
        return out;
    };
    for (sid, entry) in slots {
        if sid.is_empty() {
            continue;
        }
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(src) = obj
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let tint = obj.get("tint").and_then(Value::as_bool);
        out.insert(
            sid.clone(),
            SlotChoice {
                source: src.to_string(),
                tint,
            },
        );
    }
    out
}

/// Find the best matching PNG file for `source` at logical `size`.
pub fn find_png_in_source(source: &Path, size: u32) -> Option<PathBuf> {
    if source.is_file() {
        let is_png = source
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("png"))
            .unwrap_or(false);
        return if is_png { Some(source.to_path_buf()) } else { None };
    }
    let folder = source.parent()?;
    let name = source.file_name()?.to_str()?;
    if name.is_empty() || !folder.is_dir() {
        return None;
    }

    let mut candidates = vec![
        folder.join("png-full").join(format!("{name}_{size}.png")),
        folder.join(format!("{name}_{size}.png")),
        folder.join(format!("{name}-{size}.png")),
    ];

    // Nearest PNG: larger sizes first (downscaling is sharper than upscaling), then smaller.
    let mut bigger: Vec<u32> = PNG_SIZES.iter().copied().filter(|&z| z >= size).collect();
    bigger.sort_unstable();
    let mut smaller: Vec<u32> = PNG_SIZES.iter().copied().filter(|&z| z < size).collect();
    smaller.sort_unstable_by(|a, b| b.cmp(a));
    for z in bigger.into_iter().chain(smaller) {
        candidates.push(folder.join("png-full").join(format!("{name}_{z}.png")));
        candidates.push(folder.join(format!("{name}_{z}.png")));
    }
    candidates.push(folder.join("png-256").join(format!("{name}-256.png")));
    candidates.push(folder.join("png-32").join(format!("{name}-32.png")));
    candidates.push(folder.join(format!("{name}.png")));

    candidates.into_iter().find(|p| p.is_file())
}

/// Resolve a user-assigned slot PNG from `icons.json` + asset source roots.
pub fn resolve_slot_png(slot: &str, size: u32, default_tint: bool) -> Option<ResolvedPng> {
    let choices = read_user_choices(&icons_file());
    let choice = choices.get(slot)?;
    let tint = choice.tint.unwrap_or(default_tint);
    let src_path = expand_tilde(&choice.source);
    if src_path.is_absolute() {
        return find_png_in_source(&src_path, size).map(|path| ResolvedPng { path, tint });
    }
    for root in source_roots() {
        let cand = root.join(&src_path);
        if let Some(path) = find_png_in_source(&cand, size) {
            return Some(ResolvedPng { path, tint });
        }
    }
    None
}

/// Resolve an icon name (or absolute PNG path) from XDG icon directories and `/usr/share/pixmaps`.
pub fn resolve_icon_png(name: &str, size: u32) -> Option<PathBuf> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let as_path = Path::new(trimmed);
    if as_path.is_absolute() {
        return if as_path.is_file() {
            Some(as_path.to_path_buf())
        } else {
            None
        };
    }

    let mut dirs = Vec::new();
    dirs.push(paths::xdg_base(XdgKind::Data).join("icons"));
    let data_dirs = env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    for d in data_dirs.split(':') {
        if !d.is_empty() {
            dirs.push(PathBuf::from(d).join("icons"));
        }
    }
    dirs.push(PathBuf::from("/usr/share/pixmaps"));

    let size_order: Vec<String> = {
        let mut s = vec![format!("{size}x{size}")];
        for &z in &[512u32, 256, 128, 96, 64, 48, 32, 24, 16] {
            let tag = format!("{z}x{z}");
            if !s.contains(&tag) {
                s.push(tag);
            }
        }
        s
    };

    for base in &dirs {
        for theme in &["hicolor", "Adwaita", "Papirus", "breeze"] {
            for sz in &size_order {
                for cat in &["apps", "status", "devices", "actions"] {
                    let cand = base.join(theme).join(sz).join(cat).join(format!("{trimmed}.png"));
                    if cand.is_file() {
                        return Some(cand);
                    }
                }
            }
        }
        let direct = base.join(format!("{trimmed}.png"));
        if direct.is_file() {
            return Some(direct);
        }
    }
    None
}

/// Lightweight cached signature helper for `icons.json`.
pub fn icons_signature() -> Option<FileSig> {
    config::signature(&icons_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn test_find_png_in_source_prefers_exact_and_larger_nearest() {
        let dir = env::temp_dir().join(format!(
            "nfua-rust-lab-assets-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let set_dir = dir.join("Icons");
        let full = set_dir.join("png-full");
        fs::create_dir_all(&full).unwrap();

        let p24 = full.join("plane_24.png");
        let p48 = full.join("plane_48.png");
        fs::write(&p24, b"png").unwrap();
        fs::write(&p48, b"png").unwrap();

        let src = set_dir.join("plane");
        // Asking for 32 -> nearest larger is 48
        assert_eq!(find_png_in_source(&src, 32), Some(p48));
        // Asking for 24 -> exact 24
        assert_eq!(find_png_in_source(&src, 24), Some(p24));

        // Direct file path
        let direct = dir.join("custom.png");
        fs::write(&direct, b"png").unwrap();
        assert_eq!(find_png_in_source(&direct, 32), Some(direct));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_read_user_choices_valid_and_invalid() {
        let dir = env::temp_dir().join(format!(
            "nfua-rust-lab-icons-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("icons.json");
        fs::write(
            &file,
            r#"{"format":1,"slots":{"osd.airplane-on":{"source":"/tmp/a.png","tint":false}}}"#,
        )
        .unwrap();
        let map = read_user_choices(&file);
        assert_eq!(
            map.get("osd.airplane-on"),
            Some(&SlotChoice {
                source: "/tmp/a.png".into(),
                tint: Some(false),
            })
        );

        // Wrong format -> empty
        fs::write(&file, r#"{"format":99,"slots":{}}"#).unwrap();
        assert!(read_user_choices(&file).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
