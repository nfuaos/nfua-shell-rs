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

/// `Icon=` of the desktop entry that belongs to one of `names` (binary, app name; best first).
/// Per name: file name or `StartupWMClass`, then the program of `Exec=`, then `Name=`.
pub fn desktop_icon_in(names: &[String], dirs: &[PathBuf]) -> Option<String> {
    let mut entries: Vec<([String; 4], String)> = Vec::new();
    for dir in dirs {
        for ent in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = ent.path();
            if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let field = |key: &str| {
                text.lines()
                    .map(str::trim)
                    .skip_while(|l| *l != "[Desktop Entry]")
                    .skip(1)
                    .take_while(|l| !l.starts_with('['))
                    .find_map(|l| l.strip_prefix(key)?.trim_start().strip_prefix('='))
                    .map(|v| v.trim().to_string())
                    .unwrap_or_default()
            };
            let icon = field("Icon");
            if icon.is_empty() {
                continue;
            }
            let prog = parse_desktop_exec(&field("Exec")).map(|(p, _)| p).unwrap_or_default();
            let stem = path.file_stem().map(|s| s.to_string_lossy().to_lowercase());
            entries.push((
                [
                    stem.unwrap_or_default(),
                    field("StartupWMClass").to_lowercase(),
                    prog.rsplit('/').next().unwrap_or("").to_lowercase(),
                    field("Name").to_lowercase(),
                ],
                icon,
            ));
        }
    }
    let names = names.iter().map(|n| n.trim().to_lowercase()).filter(|n| !n.is_empty());
    for name in names {
        for col in 0..4 {
            if let Some((_, icon)) = entries.iter().find(|(f, _)| f[col] == name) {
                return Some(icon.clone());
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
#[allow(clippy::too_many_arguments)]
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

/// Insertion gap (`0..=rects.len()`) under a bar-local pointer position while a tray icon is
/// dragged over the visible icons. Works for one row, one column and a multi-column grid.
pub fn tray_drop_gap(rects: &[[i32; 4]], lx: i32, ly: i32, vertical: bool) -> usize {
    let single_column = vertical && tray_is_single_column(rects);
    rects
        .iter()
        .filter(|[x, y, w, h]| {
            if !vertical {
                lx > x + w / 2
            } else if single_column {
                ly > y + h / 2
            } else {
                ly >= y + h || (ly >= *y && lx > x + w / 2)
            }
        })
        .count()
}

/// Convert a visual gap into an index among the *other* icons (what `apply_tray_move` expects):
/// the dragged icon leaves its own slot, so gaps to its right shift by one.
pub fn tray_landing_index(gap: usize, dragged_bar_idx: Option<usize>) -> usize {
    match dragged_bar_idx {
        Some(own) if own < gap => gap - 1,
        _ => gap,
    }
}

/// Bar-local `[x, y, w, h]` of the accent drop bar, centred on the boundary at `gap`. `before` is
/// the part just ahead of the first icon (the overflow chevron), used when no icon is visible.
pub fn tray_drop_indicator_rect(
    rects: &[[i32; 4]],
    gap: usize,
    before: [i32; 4],
    vertical: bool,
    thickness: i32,
) -> [i32; 4] {
    let t = thickness.max(1);
    let horizontal_line = vertical && tray_is_single_column(rects);
    // Cell next to the boundary, and whether the boundary is its far edge.
    let ([x, y, w, h], far) = match (rects.get(gap), rects.last()) {
        (Some(r), _) => (*r, false),
        (None, Some(last)) => (*last, true),
        (None, None) => (before, true),
    };
    if horizontal_line {
        [x, y + if far { h } else { 0 } - t / 2, w, t]
    } else {
        [x + if far { w } else { 0 } - t / 2, y, t, h]
    }
}

fn tray_is_single_column(rects: &[[i32; 4]]) -> bool {
    rects.windows(2).all(|p| p[0][1] != p[1][1])
}
