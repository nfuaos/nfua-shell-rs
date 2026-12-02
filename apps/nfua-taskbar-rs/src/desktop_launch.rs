//! `.desktop` Exec= resolver & tray icon visibility/order state helpers for `nfua-taskbar-rs`.
//!
//! - Resolves pinned app IDs (e.g. `nfua-explorer`, `google-chrome-canary`, `org.kde.*`, Flatpak)
//!   by searching XDG `applications/` directories for `<id>.desktop` (case-insensitive & matching
//!   `StartupWMClass`), parsing `Exec=`, stripping freedesktop field codes (`%u`, `%U`, `%f`, `%F`,
//!   `%i`, `%c`, `%k`, etc.), and splitting shell-quoted tokens cleanly.
//! - Provides pure, unit-tested tray icon drag-to-hide / drag-to-show / reorder logic matching
//!   Python `tray.py` (`tray.shown` + `tray.order`).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::paths::{self, XdgKind};

/// Parse a freedesktop `.desktop` `Exec=` line into `(program, args)`, stripping field codes.
pub fn parse_desktop_exec(exec_line: &str) -> Option<(String, Vec<String>)> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = exec_line.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
        } else if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\' {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            } else {
                cur.push(ch);
            }
        } else {
            match ch {
                '\'' => in_single = true,
                '"' => in_double = true,
                '\\' => {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                }
                c if c.is_whitespace() => {
                    if !cur.is_empty() {
                        tokens.push(std::mem::take(&mut cur));
                    }
                }
                _ => cur.push(ch),
            }
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }

    // Strip freedesktop field codes (%u, %U, %f, %F, %i, %c, %k, %d, %D, %n, %N, %v, %m)
    let mut cleaned = Vec::with_capacity(tokens.len());
    for tok in tokens {
        if tok.starts_with('%') && tok.len() == 2 {
            let code = tok.as_bytes()[1];
            if matches!(
                code,
                b'f' | b'F' | b'u' | b'U' | b'd' | b'D' | b'n' | b'N' | b'i' | b'c' | b'k' | b'v' | b'm'
            ) {
                continue;
            }
        }
        // Also handle escaped %% -> %
        let unesc = tok.replace("%%", "%");
        if !unesc.is_empty() {
            cleaned.push(unesc);
        }
    }

    if cleaned.is_empty() {
        return None;
    }
    let prog = cleaned.remove(0);
    Some((prog, cleaned))
}

/// Extract `Exec=` from the `[Desktop Entry]` section of `.desktop` file text.
pub fn extract_exec_from_desktop_text(text: &str) -> Option<String> {
    let mut in_entry = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') {
            in_entry = t == "[Desktop Entry]";
            continue;
        }
        if !in_entry || t.starts_with('#') {
            continue;
        }
        if let Some(rest) = t.strip_prefix("Exec=") {
            let v = rest.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn extract_wmclass_from_desktop_text(text: &str) -> Option<String> {
    let mut in_entry = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') {
            in_entry = t == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        if let Some(rest) = t.strip_prefix("StartupWMClass=") {
            let v = rest.trim();
            if !v.is_empty() {
                return Some(v.to_lowercase());
            }
        }
    }
    None
}

pub(crate) fn desktop_search_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![paths::xdg_base(XdgKind::Data).join("applications")];
    if let Ok(xdg) = env::var("XDG_DATA_DIRS") {
        for part in xdg.split(':') {
            let p = part.trim();
            if !p.is_empty() {
                let d = PathBuf::from(p).join("applications");
                if !dirs.contains(&d) {
                    dirs.push(d);
                }
            }
        }
    }
    for fallback in [
        "/usr/local/share/applications",
        "/usr/share/applications",
        "/var/lib/flatpak/exports/share/applications",
    ] {
        let d = PathBuf::from(fallback);
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    dirs
}

/// Resolve an app ID (or `.desktop` path) in explicit `dirs` to `(program, args)`.
pub fn resolve_app_command_in(app_id: &str, dirs: &[PathBuf]) -> Option<(String, Vec<String>)> {
    let raw = app_id.trim();
    if raw.is_empty() {
        return None;
    }
    // Direct path to a .desktop file
    if raw.ends_with(".desktop") && Path::new(raw).is_file() {
        if let Ok(text) = fs::read_to_string(raw) {
            if let Some(exec) = extract_exec_from_desktop_text(&text) {
                return parse_desktop_exec(&exec);
            }
        }
    }

    let id = raw.strip_suffix(".desktop").unwrap_or(raw);
    let id_low = id.to_lowercase();

    // 1. Exact `<id>.desktop` lookup across dirs
    for dir in dirs {
        let exact = dir.join(format!("{id}.desktop"));
        if exact.is_file() {
            if let Ok(text) = fs::read_to_string(&exact) {
                if let Some(exec) = extract_exec_from_desktop_text(&text) {
                    if let Some(cmd) = parse_desktop_exec(&exec) {
                        return Some(cmd);
                    }
                }
            }
        }
    }

    // 2. Case-insensitive filename match, then StartupWMClass match
    let mut wmclass_match: Option<(String, Vec<String>)> = None;
    for dir in dirs {
        let Ok(rd) = fs::read_dir(dir) else {
            continue;
        };
        for ent in rd.flatten() {
            let fname = ent.file_name().to_string_lossy().into_owned();
            if !fname.ends_with(".desktop") {
                continue;
            }
            let stem_low = fname
                .strip_suffix(".desktop")
                .unwrap_or(&fname)
                .to_lowercase();
            let path = ent.path();
            if stem_low == id_low {
                if let Ok(text) = fs::read_to_string(&path) {
                    if let Some(exec) = extract_exec_from_desktop_text(&text) {
                        if let Some(cmd) = parse_desktop_exec(&exec) {
                            return Some(cmd);
                        }
                    }
                }
            } else if wmclass_match.is_none() {
                if let Ok(text) = fs::read_to_string(&path) {
                    if extract_wmclass_from_desktop_text(&text).as_deref() == Some(id_low.as_str()) {
                        if let Some(exec) = extract_exec_from_desktop_text(&text) {
                            wmclass_match = parse_desktop_exec(&exec);
                        }
                    }
                }
            }
        }
    }
    wmclass_match
}

/// Resolve an app ID to `(program, args)` using standard XDG application dirs,
/// falling back to running `app_id` directly on PATH.
pub fn resolve_app_command(app_id: &str) -> (String, Vec<String>) {
    let dirs = desktop_search_dirs();
    if let Some(cmd) = resolve_app_command_in(app_id, &dirs) {
        return cmd;
    }
    (app_id.strip_suffix(".desktop").unwrap_or(app_id).to_string(), Vec::new())
}

/// Check if an executable exists on `PATH`.
pub fn command_on_path(name: &str) -> bool {
    if name.contains('/') {
        return Path::new(name).is_file();
    }
    if let Ok(path_var) = env::var("PATH") {
        for dir in path_var.split(':') {
            if !dir.is_empty() && Path::new(dir).join(name).is_file() {
                return true;
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// System Tray Drag-to-Hide / Drag-to-Show / Reorder Pure State Helpers
// ---------------------------------------------------------------------------

/// Move `id` either onto the taskbar (`shown = true`, at optional `insert_index` among visible bar IDs)
/// or into overflow (`shown = false`, at optional `overflow_index` among hidden IDs), updating both
/// `tray_shown` and `tray_order` cleanly (matching Python `tray.py` `move_icon()` 1:1).
pub fn apply_tray_move(
    all_active_ids: &[String],
    bar_ids_before: &[String],
    overflow_ids_before: &[String],
    tray_shown: &mut Option<Vec<String>>,
    tray_order: &mut Vec<String>,
    id: &str,
    target_shown: bool,
    target_index: Option<usize>,
) {
    if id.is_empty() {
        return;
    }
    // Ensure tray_order knows all active IDs
    for a in all_active_ids {
        if !tray_order.contains(a) {
            tray_order.push(a.clone());
        }
    }
    if !tray_order.iter().any(|x| x == id) {
        tray_order.push(id.to_string());
    }
    // Ensure tray_shown is initialized from current visible bar IDs
    let vis = tray_shown.get_or_insert_with(|| bar_ids_before.to_vec());

    // Update tray_order position
    tray_order.retain(|x| x != id);
    if target_shown {
        let others: Vec<&String> = bar_ids_before.iter().filter(|x| x.as_str() != id).collect();
        if let Some(idx) = target_index {
            if idx < others.len() {
                if let Some(pos) = tray_order.iter().position(|x| x == others[idx]) {
                    tray_order.insert(pos, id.to_string());
                } else {
                    tray_order.push(id.to_string());
                }
            } else if let Some(last) = others.last() {
                if let Some(pos) = tray_order.iter().position(|x| x == *last) {
                    tray_order.insert(pos + 1, id.to_string());
                } else {
                    tray_order.push(id.to_string());
                }
            } else {
                tray_order.push(id.to_string());
            }
        } else if let Some(last) = others.last() {
            if let Some(pos) = tray_order.iter().position(|x| x == *last) {
                tray_order.insert(pos + 1, id.to_string());
            } else {
                tray_order.push(id.to_string());
            }
        } else {
            tray_order.push(id.to_string());
        }
        if !vis.iter().any(|x| x == id) {
            vis.push(id.to_string());
        }
    } else {
        // Moving to overflow (or reordering inside overflow)
        let others: Vec<&String> = overflow_ids_before
            .iter()
            .filter(|x| x.as_str() != id)
            .collect();
        if let Some(idx) = target_index {
            if idx < others.len() {
                if let Some(pos) = tray_order.iter().position(|x| x == others[idx]) {
                    tray_order.insert(pos, id.to_string());
                } else {
                    tray_order.push(id.to_string());
                }
            } else {
                tray_order.push(id.to_string());
            }
        } else {
            tray_order.push(id.to_string());
        }
        vis.retain(|x| x != id);
    }
}
