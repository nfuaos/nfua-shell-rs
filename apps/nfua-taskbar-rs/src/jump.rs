//! Jump Lists for taskbar button right-click menus (`jump.py` + `.desktop` Actions parity).
//!
//! - Parses `.desktop` `[Desktop Action <id>]` entries (respecting `Actions=` order from
//!   `[Desktop Entry]`) plus `Name=`, `Exec=`, and `MimeType=`.
//! - Parses `$XDG_DATA_HOME/recently-used.xbel` (default `~/.local/share/recently-used.xbel`)
//!   on demand when a jump list opens, matching by app name / exec basename (falling back to
//!   MIME type when the app doesn't register itself in XBEL), newest first.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::paths::{self, XdgKind};

use crate::desktop_launch::{desktop_search_dirs, parse_desktop_exec};

const MAX_XBEL_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CHECKED: usize = 80;
const SLOW_PREFIXES: &[&str] = &["/mnt/", "/media/", "/run/media/", "/run/user/"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopAction {
    pub id: String,
    pub name: String,
    pub icon: String,
    pub exec: String,
}

#[derive(Debug, Clone, Default)]
pub struct DesktopJumpInfo {
    pub name: String,
    pub exe_base: String,
    pub mime_types: Vec<String>,
    pub actions: Vec<DesktopAction>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentFile {
    pub uri: String,
    pub path: String,
    pub name: String,
    pub mime: String,
}

/// Parse `[Desktop Entry]` metadata + `[Desktop Action ...]` sections from `.desktop` file text.
pub fn parse_desktop_jump_info(text: &str) -> DesktopJumpInfo {
    let mut info = DesktopJumpInfo::default();
    let mut action_order: Vec<String> = Vec::new();
    let mut actions_map: HashMap<String, DesktopAction> = HashMap::new();
    let mut cur_section = String::new();

    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if t.starts_with('[') && t.ends_with(']') {
            cur_section = t[1..t.len() - 1].to_string();
            if let Some(aid) = cur_section.strip_prefix("Desktop Action ") {
                actions_map
                    .entry(aid.to_string())
                    .or_insert_with(|| DesktopAction {
                        id: aid.to_string(),
                        name: String::new(),
                        icon: String::new(),
                        exec: String::new(),
                    });
            }
            continue;
        }
        let Some((k, v)) = t.split_once('=') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim();
        if cur_section == "Desktop Entry" {
            match k {
                "Name" => info.name = v.to_string(),
                "Exec" => {
                    if let Some((prog, _)) = parse_desktop_exec(v) {
                        info.exe_base = Path::new(&prog)
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or(&prog)
                            .to_lowercase();
                    }
                }
                "Actions" => {
                    action_order = v
                        .split(';')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect();
                }
                "MimeType" => {
                    info.mime_types = v
                        .split(';')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect();
                }
                _ => {}
            }
        } else if let Some(aid) = cur_section.strip_prefix("Desktop Action ") {
            if let Some(act) = actions_map.get_mut(aid) {
                match k {
                    "Name" => act.name = v.to_string(),
                    "Icon" => act.icon = v.to_string(),
                    "Exec" => act.exec = v.to_string(),
                    _ => {}
                }
            }
        }
    }

    if !action_order.is_empty() {
        for aid in action_order {
            if let Some(act) = actions_map.remove(&aid) {
                if !act.name.is_empty() && !act.exec.is_empty() {
                    info.actions.push(act);
                }
            }
        }
    } else {
        let mut rest: Vec<DesktopAction> = actions_map
            .into_values()
            .filter(|a| !a.name.is_empty() && !a.exec.is_empty())
            .collect();
        rest.sort_by(|a, b| a.id.cmp(&b.id));
        info.actions = rest;
    }

    info
}

/// Find and parse the `.desktop` file for `app_id` across `dirs`.
pub fn load_desktop_jump_info_in(app_id: &str, dirs: &[PathBuf]) -> DesktopJumpInfo {
    let raw = app_id.trim();
    if raw.is_empty() {
        return DesktopJumpInfo::default();
    }
    if raw.ends_with(".desktop") && Path::new(raw).is_file() {
        if let Ok(t) = fs::read_to_string(raw) {
            return parse_desktop_jump_info(&t);
        }
    }
    let id = raw.strip_suffix(".desktop").unwrap_or(raw);
    let id_low = id.to_lowercase();
    for dir in dirs {
        let exact = dir.join(format!("{id}.desktop"));
        if exact.is_file() {
            if let Ok(t) = fs::read_to_string(&exact) {
                return parse_desktop_jump_info(&t);
            }
        }
    }
    for dir in dirs {
        let Ok(rd) = fs::read_dir(dir) else { continue };
        for ent in rd.flatten() {
            let fname = ent.file_name().to_string_lossy().into_owned();
            if !fname.ends_with(".desktop") {
                continue;
            }
            let stem_low = fname
                .strip_suffix(".desktop")
                .unwrap_or(&fname)
                .to_lowercase();
            if stem_low == id_low {
                if let Ok(t) = fs::read_to_string(ent.path()) {
                    return parse_desktop_jump_info(&t);
                }
            }
        }
    }
    DesktopJumpInfo::default()
}

pub fn load_desktop_jump_info(app_id: &str) -> DesktopJumpInfo {
    load_desktop_jump_info_in(app_id, &desktop_search_dirs())
}

pub fn xbel_path() -> PathBuf {
    paths::xdg_base(XdgKind::Data).join("recently-used.xbel")
}

fn unescape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(idx) = rest.find('&') {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + 1..];
        if let Some(semi) = after.find(';') {
            let ent = &after[..semi];
            match ent {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    if let Some(ch) = u32::from_str_radix(&ent[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                    {
                        out.push(ch);
                    }
                }
                _ if ent.starts_with('#') => {
                    if let Some(ch) = ent[1..].parse::<u32>().ok().and_then(char::from_u32) {
                        out.push(ch);
                    }
                }
                _ => {
                    out.push('&');
                    out.push_str(ent);
                    out.push(';');
                }
            }
            rest = &after[semi + 1..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Decode a `file://` URI into a local filesystem path (matching `jump.py` `path_of`).
pub fn uri_to_local_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let path_enc = if rest.starts_with('/') {
        rest
    } else if let Some(after_lh) = rest.strip_prefix("localhost/") {
        return percent_decode(&format!("/{after_lh}"));
    } else {
        return None;
    };
    percent_decode(path_enc)
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    if v == 0 {
                        return None;
                    }
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        if bytes[i] == 0 {
            return None;
        }
        out.push(bytes[i]);
        i += 1;
    }
    let decoded = String::from_utf8(out).ok()?;
    if decoded.starts_with('/') {
        Some(decoded)
    } else {
        None
    }
}

fn extract_attr(tag: &str, name: &str) -> Option<String> {
    let pat_dq = format!("{name}=\"");
    if let Some(start) = tag.find(&pat_dq) {
        let rest = &tag[start + pat_dq.len()..];
        if let Some(end) = rest.find('"') {
            return Some(unescape_xml(&rest[..end]));
        }
    }
    let pat_sq = format!("{name}='");
    if let Some(start) = tag.find(&pat_sq) {
        let rest = &tag[start + pat_sq.len()..];
        if let Some(end) = rest.find('\'') {
            return Some(unescape_xml(&rest[..end]));
        }
    }
    None
}

fn command_basename(exec_attr: &str) -> String {
    let first = exec_attr
        .trim()
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches(|c| c == '\'' || c == '"');
    Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first)
        .to_lowercase()
}

#[derive(Debug, Clone)]
struct XbelRow {
    when: String,
    uri: String,
    mime: String,
    app_names: HashSet<String>,
    programs: HashSet<String>,
}

/// Parse `recently-used.xbel` XML text into structured rows.
fn parse_xbel_text(xml: &str) -> Vec<XbelRow> {
    let mut rows = Vec::new();
    let mut cur: Option<XbelRow> = None;

    let mut pos = 0;
    let bytes = xml.as_bytes();
    while pos < bytes.len() {
        let Some(lt_rel) = xml[pos..].find('<') else {
            break;
        };
        let lt = pos + lt_rel;
        let Some(gt_rel) = xml[lt + 1..].find('>') else {
            break;
        };
        let gt = lt + 1 + gt_rel;
        let tag = xml[lt + 1..gt].trim();
        pos = gt + 1;

        if tag.starts_with("bookmark ") || tag == "bookmark" {
            if let Some(prev) = cur.take() {
                rows.push(prev);
            }
            let uri = extract_attr(tag, "href").unwrap_or_default();
            if uri.starts_with("file://") {
                let mut when = extract_attr(tag, "modified").unwrap_or_default();
                for k in ["visited", "added"] {
                    if let Some(v) = extract_attr(tag, k) {
                        if v > when {
                            when = v;
                        }
                    }
                }
                let row = XbelRow {
                    when,
                    uri,
                    mime: String::new(),
                    app_names: HashSet::new(),
                    programs: HashSet::new(),
                };
                if tag.ends_with('/') {
                    rows.push(row);
                } else {
                    cur = Some(row);
                }
            }
        } else if tag == "/bookmark" {
            if let Some(done) = cur.take() {
                rows.push(done);
            }
        } else if let Some(ref mut row) = cur {
            if tag.starts_with("mime:mime-type") {
                if let Some(mt) = extract_attr(tag, "type") {
                    row.mime = mt;
                }
            } else if tag.starts_with("bookmark:application") {
                if let Some(name) = extract_attr(tag, "name") {
                    if !name.is_empty() {
                        row.app_names.insert(name.to_lowercase());
                    }
                }
                if let Some(ex) = extract_attr(tag, "exec") {
                    let prog = command_basename(&ex);
                    if !prog.is_empty() {
                        row.programs.insert(prog);
                    }
                }
                if let Some(m) = extract_attr(tag, "modified") {
                    if m > row.when {
                        row.when = m;
                    }
                }
            }
        }
    }
    if let Some(done) = cur {
        rows.push(done);
    }
    rows
}

fn path_exists_safe(path: &str) -> bool {
    if SLOW_PREFIXES.iter().any(|p| path.starts_with(p)) {
        return true;
    }
    Path::new(path).exists()
}

/// Filter recent files from XBEL XML text matching `names`, `exe`, or fallback `mimes`.
pub fn recent_files_from_xbel_text(
    xml: &str,
    names: &[&str],
    exe: &str,
    mimes: &[String],
    limit: usize,
    check_exists: bool,
) -> Vec<RecentFile> {
    let name_set: HashSet<String> = names
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase())
        .collect();
    let exe_low = Path::new(exe)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(exe)
        .to_lowercase();

    let rows = parse_xbel_text(xml);
    let mut matched: Vec<XbelRow> = rows
        .iter()
        .filter(|r| {
            r.app_names.iter().any(|n| name_set.contains(n))
                || (!exe_low.is_empty() && r.programs.contains(&exe_low))
        })
        .cloned()
        .collect();

    if matched.is_empty() && !mimes.is_empty() {
        let mset: HashSet<&str> = mimes.iter().map(String::as_str).collect();
        matched = rows
            .into_iter()
            .filter(|r| !r.mime.is_empty() && mset.contains(r.mime.as_str()))
            .collect();
    }

    matched.sort_by(|a, b| b.when.cmp(&a.when));

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut checked = 0usize;
    for r in matched {
        if out.len() >= limit || checked >= MAX_CHECKED {
            break;
        }
        if !seen.insert(r.uri.clone()) {
            continue;
        }
        let Some(path) = uri_to_local_path(&r.uri) else {
            continue;
        };
        checked += 1;
        if check_exists && !path_exists_safe(&path) {
            continue;
        }
        let name = Path::new(path.trim_end_matches('/'))
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&path)
            .to_string();
        out.push(RecentFile {
            uri: r.uri,
            path,
            name,
            mime: r.mime,
        });
    }
    out
}

/// Read recent files for `app_id` from `$XDG_DATA_HOME/recently-used.xbel`.
pub fn recent_files_for_app(
    app_id: &str,
    info: &DesktopJumpInfo,
    limit: usize,
) -> Vec<RecentFile> {
    let path = xbel_path();
    let Ok(meta) = fs::metadata(&path) else {
        return Vec::new();
    };
    if meta.len() > MAX_XBEL_BYTES {
        return Vec::new();
    }
    let Ok(xml) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let stem = app_id.strip_suffix(".desktop").unwrap_or(app_id);
    let mut names = vec![app_id, stem];
    if !info.name.is_empty() {
        names.push(info.name.as_str());
    }
    let exe = if !info.exe_base.is_empty() {
        info.exe_base.as_str()
    } else {
        stem
    };
    recent_files_from_xbel_text(&xml, &names, exe, &info.mime_types, limit, true)
}
