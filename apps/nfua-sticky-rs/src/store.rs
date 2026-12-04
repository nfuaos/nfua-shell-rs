//! Atomic per-note JSON storage, settings, and read-only automation gate.
//!
//! 1:1 file-format parity with Python `nfua-sticky`:
//! - Notes: `~/.local/share/nfua/sticky/notes/<id>.json` (atomic fsync'd writes)
//! - Settings: `~/.config/nfua/sticky/settings.json`
//! - List window geometry: `~/.config/nfua/sticky/list-window.json`

use std::collections::HashSet;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};

pub const APP: &str = "nfua-sticky";
pub const SHORT: &str = "sticky";
pub const DISPLAY_NAME: &str = "Sticky Notes";
pub const VERSION: &str = "0.1.0";
pub const FORMAT: u32 = 1;
pub const KEEP_DELETED_DAYS: i64 = 7;

pub const COLOURS: &[&str] = &["yellow", "green", "pink", "purple", "blue", "grey"];

pub fn colour_display_name(c: &str) -> &'static str {
    match c {
        "yellow" => "Yellow",
        "green" => "Green",
        "pink" => "Pink",
        "purple" => "Purple",
        "blue" => "Blue",
        "grey" => "Grey",
        _ => "Yellow",
    }
}

pub fn is_valid_colour(c: &str) -> bool {
    COLOURS.contains(&c)
}

pub fn is_valid_id(id: &str) -> bool {
    let len = id.len();
    (8..=40).contains(&len) && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Generate a 16-character lowercase hex note ID using `/dev/urandom` (with time/pid fallback).
pub fn new_id() -> String {
    let mut bytes = [0u8; 8];
    let mut got = false;
    if let Ok(mut f) = File::open("/dev/urandom") {
        use std::io::Read;
        if f.read_exact(&mut bytes).is_ok() {
            got = true;
        }
    }
    if !got {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x5eed_cafe);
        let mixed = nanos ^ ((std::process::id() as u64) << 32);
        bytes = mixed.to_le_bytes();
    }
    let mut s = String::with_capacity(16);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

// ---------------------------------------------------------------------------
// Automation / read-only gate
// ---------------------------------------------------------------------------

const AUTOMATION_PREFIXES: &[&str] = &["CLAUDE", "ANTIGRAVITY", "AGY"];
const MAX_PROC_DEPTH: usize = 64;

fn is_automation_var(key: &str) -> bool {
    let up = key.to_ascii_uppercase();
    AUTOMATION_PREFIXES.iter().any(|p| up.starts_with(p))
}

pub fn gate_reason() -> Option<String> {
    for (k, v) in env::vars() {
        if !v.is_empty() && is_automation_var(&k) {
            return Some(
                "Started from an automation session: Sticky Notes only reads here. To write notes, open Sticky Notes yourself.".to_string(),
            );
        }
    }
    if env::var("NFUA_STICKY_READONLY")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return Some("Read-only mode ($NFUA_STICKY_READONLY): nothing is written.".to_string());
    }
    None
}

/// True iff `base` (`/proc/<pid>`) is the user's own `systemd --user` manager
/// (`ppid == 1`, `comm == systemd`, `cmdline == [/usr]/lib/systemd/systemd --user`).
/// PAM spawns `systemd --user` as root then drops UID (`PR_SET_DUMPABLE=0`), so its
/// `/proc/<pid>/environ` is `EACCES` for non-root children; stopping the walk cleanly
/// here prevents false-positive read-only lockouts for desktop-launched apps.
fn is_user_systemd(base: &Path) -> bool {
    let Ok(stat) = fs::read_to_string(base.join("stat")) else {
        return false;
    };
    let Some((comm_part, after)) = stat.rsplit_once(')') else {
        return false;
    };
    let comm = comm_part
        .split_once('(')
        .map(|(_, c)| c)
        .unwrap_or("");
    let ppid = after
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    if ppid != 1 || comm != "systemd" {
        return false;
    }
    let Ok(cmd) = fs::read(base.join("cmdline")) else {
        return false;
    };
    let args: Vec<&[u8]> = cmd.split(|&b| b == 0).collect();
    args.len() >= 2
        && (args[0] == b"/usr/lib/systemd/systemd" || args[0] == b"/lib/systemd/systemd")
        && args[1] == b"--user"
}

fn peer_gate_in_proc(pid: u32, proc_root: &Path) -> Option<String> {
    let my_pid = std::process::id();
    if pid == my_pid {
        return None;
    }
    if pid <= 1 {
        return Some(
            "Started from an automation session: Sticky Notes only reads here. To write notes, open Sticky Notes yourself.".to_string(),
        );
    }
    let my_uid = paths::real_uid();
    let mut seen = HashSet::new();
    let mut cur = pid;
    while cur > 1 {
        if seen.contains(&cur) || seen.len() >= MAX_PROC_DEPTH {
            return Some("Peer process tree check failed closed.".to_string());
        }
        seen.insert(cur);
        let base = proc_root.join(cur.to_string());
        match fs::read(base.join("environ")) {
            Ok(raw) => {
                for entry in raw.split(|&b| b == 0) {
                    if let Some(eq) = entry.iter().position(|&b| b == b'=') {
                        let k = String::from_utf8_lossy(&entry[..eq]);
                        let v = &entry[eq + 1..];
                        if !v.is_empty() && is_automation_var(&k) {
                            return Some(
                                "Started from an automation session: Sticky Notes only reads here. To write notes, open Sticky Notes yourself.".to_string(),
                            );
                        }
                    }
                }
            }
            Err(_) => {
                if cur == pid || my_uid == 0 {
                    return Some("Peer environment unreadable.".to_string());
                }
                if is_user_systemd(&base) {
                    return None;
                }
                match fs::metadata(&base) {
                    Ok(meta) if meta.uid() == my_uid => {
                        return Some("Peer parent environment unreadable.".to_string());
                    }
                    Err(_) => return Some("Peer parent vanished.".to_string()),
                    _ => {}
                }
            }
        }
        let stat_raw = match fs::read(base.join("stat")) {
            Ok(b) => b,
            Err(_) => return Some("Peer stat unreadable.".to_string()),
        };
        let rparen = match stat_raw.iter().rposition(|&b| b == b')') {
            Some(i) => i,
            None => return Some("Malformed /proc stat.".to_string()),
        };
        let rest = String::from_utf8_lossy(&stat_raw[rparen + 1..]);
        let ppid: u32 = rest
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if ppid == 0 {
            return Some("Peer ppid zero.".to_string());
        }
        cur = ppid;
    }
    None
}

/// Fail-closed process-tree gate for Unix socket peers.
pub fn peer_gate(pid: u32) -> Option<String> {
    peer_gate_in_proc(pid, Path::new("/proc"))
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

pub fn settings_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join(SHORT)
        .join("settings.json")
}

pub fn list_window_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join(SHORT)
        .join("list-window.json")
}

pub fn key_table() -> KeyTable {
    let mut keys = KeyTable::new();
    keys.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "light", "dark"],
            "look: follow the apps setting, or pinned light / dark",
        ),
    );
    keys.insert("colour", KeySpec::word("yellow", COLOURS, "colour of a new note"));
    keys.insert(
        "tray",
        KeySpec::bool(
            true,
            "the tray entry (New note, Notes list); with it on, Sticky Notes stays running while no note is open",
        ),
    );
    keys.insert("restore", KeySpec::bool(true, "open the notes that were open at sign-in"));
    keys.insert(
        "font_size",
        KeySpec::int(12, 9, 28, "text size of the notes (px at 100 %)"),
    );
    keys
}

#[derive(Debug, Clone)]
pub struct StickySettings {
    pub theme: String,
    pub colour: String,
    pub tray: bool,
    pub restore: bool,
    pub font_size: i32,
}

impl Default for StickySettings {
    fn default() -> Self {
        Self {
            theme: "follow".to_string(),
            colour: "yellow".to_string(),
            tray: true,
            restore: true,
            font_size: 12,
        }
    }
}

impl StickySettings {
    pub fn load() -> Self {
        let map = config::read(&settings_path());
        Self::from_map(&map)
    }

    pub fn from_map(map: &Map<String, Value>) -> Self {
        let mut s = Self::default();
        if let Some(v) = map.get("theme").and_then(Value::as_str) {
            if matches!(v, "follow" | "light" | "dark") {
                s.theme = v.to_string();
            }
        }
        if let Some(v) = map.get("colour").and_then(Value::as_str) {
            if is_valid_colour(v) {
                s.colour = v.to_string();
            }
        }
        if let Some(v) = map.get("tray").and_then(Value::as_bool) {
            s.tray = v;
        }
        if let Some(v) = map.get("restore").and_then(Value::as_bool) {
            s.restore = v;
        }
        if let Some(v) = map.get("font_size").and_then(Value::as_i64) {
            if (9..=28).contains(&v) {
                s.font_size = v as i32;
            }
        }
        s
    }

    pub fn effective_light(&self) -> bool {
        match self.theme.as_str() {
            "light" => true,
            "dark" => false,
            _ => {
                let snap = nfua_common_rs::theme::current_theme();
                snap.apps_mode == nfua_common_rs::theme::ThemeMode::Light
            }
        }
    }
}

pub fn load_list_geometry() -> Option<[i32; 4]> {
    let map = config::read(&list_window_path());
    let g = map.get("geometry")?;
    if let Some(arr) = g.as_array() {
        if arr.len() == 4 {
            let x = arr[0].as_i64()? as i32;
            let y = arr[1].as_i64()? as i32;
            let w = arr[2].as_i64()? as i32;
            let h = arr[3].as_i64()? as i32;
            if w > 0 && h > 0 {
                return Some([x, y, w, h]);
            }
        }
    } else if let Some(obj) = g.as_object() {
        let x = obj.get("x").and_then(Value::as_i64)? as i32;
        let y = obj.get("y").and_then(Value::as_i64)? as i32;
        let w = obj.get("w").and_then(Value::as_i64)? as i32;
        let h = obj.get("h").and_then(Value::as_i64)? as i32;
        if w > 0 && h > 0 {
            return Some([x, y, w, h]);
        }
    }
    None
}

pub fn save_list_geometry(geom: [i32; 4]) {
    if gate_reason().is_some() {
        return;
    }
    let mut patch = Map::new();
    patch.insert(
        "geometry".to_string(),
        json!({"x": geom[0], "y": geom[1], "w": geom[2], "h": geom[3]}),
    );
    let _ = config::merge_write(&list_window_path(), &patch, &[], false);
}

// ---------------------------------------------------------------------------
// Notes on disk
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct NoteRecord {
    pub version: u32,
    pub id: String,
    pub html: String,
    pub text: String,
    pub colour: String,
    pub geometry: Option<[i32; 4]>,
    pub open: bool,
    pub on_top: bool,
    pub created: f64,
    pub modified: f64,
    pub deleted: Option<f64>,
}

impl NoteRecord {
    pub fn new(text: &str, colour: Option<&str>, geometry: Option<[i32; 4]>, now: Option<f64>) -> Self {
        let ts = now.unwrap_or_else(now_unix);
        let col = colour
            .filter(|c| is_valid_colour(c))
            .map(str::to_string)
            .unwrap_or_else(|| StickySettings::load().colour);
        Self {
            version: FORMAT,
            id: new_id(),
            html: if text.is_empty() {
                String::new()
            } else {
                text_to_html(text)
            },
            text: text.to_string(),
            colour: col,
            geometry,
            open: true,
            on_top: false,
            created: ts,
            modified: ts,
            deleted: None,
        }
    }

    pub fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let id = obj.get("id")?.as_str()?;
        if !is_valid_id(id) {
            return None;
        }
        let geometry = obj.get("geometry").and_then(|g| {
            let arr = g.as_array()?;
            if arr.len() != 4 {
                return None;
            }
            let x = arr[0].as_f64()? as i32;
            let y = arr[1].as_f64()? as i32;
            let w = arr[2].as_f64()? as i32;
            let h = arr[3].as_f64()? as i32;
            Some([x, y, w, h])
        });
        let num = |k: &str, dflt: f64| -> f64 {
            obj.get(k)
                .and_then(|val| if val.is_boolean() { None } else { val.as_f64() })
                .unwrap_or(dflt)
        };
        let created = num("created", 0.0);
        let modified = num("modified", created);
        let deleted = match obj.get("deleted") {
            Some(Value::Null) | None => None,
            Some(val) if !val.is_boolean() => val.as_f64(),
            _ => None,
        };
        let colour = obj
            .get("colour")
            .and_then(Value::as_str)
            .filter(|c| is_valid_colour(c))
            .unwrap_or(COLOURS[0])
            .to_string();
        Some(Self {
            version: FORMAT,
            id: id.to_string(),
            html: obj
                .get("html")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            text: obj
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            colour,
            geometry,
            open: obj.get("open").and_then(Value::as_bool).unwrap_or(true),
            on_top: obj.get("on_top").and_then(Value::as_bool).unwrap_or(false),
            created,
            modified,
            deleted,
        })
    }

    pub fn to_value(&self) -> Value {
        json!({
            "version": FORMAT,
            "id": self.id,
            "html": self.html,
            "text": self.text,
            "colour": if is_valid_colour(&self.colour) { self.colour.as_str() } else { COLOURS[0] },
            "geometry": self.geometry.map(|g| json!([g[0], g[1], g[2], g[3]])).unwrap_or(Value::Null),
            "open": self.open,
            "on_top": self.on_top,
            "created": self.created,
            "modified": self.modified,
            "deleted": self.deleted.map(|d| json!(d)).unwrap_or(Value::Null),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty()
    }

    pub fn title(&self, limit: usize) -> String {
        for line in self.text.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                let chars: Vec<char> = trimmed.chars().collect();
                if chars.len() <= limit {
                    return trimmed.to_string();
                }
                let cut: String = chars[..limit.saturating_sub(1)].iter().collect();
                return format!("{}…", cut.trim_end());
            }
        }
        String::new()
    }

    pub fn matches(&self, query: &str) -> bool {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return true;
        }
        let hay = self.text.to_lowercase();
        q.split_whitespace().all(|w| hay.contains(w))
    }
}

pub fn text_to_html(text: &str) -> String {
    text.split('\n')
        .map(escape_html)
        .collect::<Vec<_>>()
        .join("<br>")
}

pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn notes_dir(create: bool) -> PathBuf {
    let d = paths::xdg_base(XdgKind::Data)
        .join("nfua")
        .join(SHORT)
        .join("notes");
    if create {
        let _ = fs::create_dir_all(&d);
        let _ = fs::set_permissions(&d, fs::Permissions::from_mode(0o700));
    }
    d
}

pub fn note_path(nid: &str) -> Result<PathBuf, String> {
    if !is_valid_id(nid) {
        return Err(format!("not a note id: {nid:?}"));
    }
    Ok(notes_dir(false).join(format!("{nid}.json")))
}

pub(crate) fn atomic_write_json(path: &Path, val: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{e}"))?;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let body = serde_json::to_string_pretty(val).map_err(|e| format!("{e}"))?;
    let written = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            // Notes are private: owner-only even under a permissive umask.
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(body.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()
    })();
    if let Err(e) = written {
        // A full disk must not leave half-written temp files next to the notes.
        let _ = fs::remove_file(&tmp);
        return Err(format!("{e}"));
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("{e}")
    })
}

pub fn save_note(note: &NoteRecord, bypass_gate: bool) -> Result<(), String> {
    if !bypass_gate {
        if let Some(why) = gate_reason() {
            return Err(why);
        }
    }
    let _ = notes_dir(true);
    let path = note_path(&note.id)?;
    atomic_write_json(&path, &note.to_value())
}

pub fn load_note(nid: &str) -> Option<NoteRecord> {
    let path = note_path(nid).ok()?;
    let raw = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    NoteRecord::from_value(&val)
}

pub fn load_all() -> (Vec<NoteRecord>, Vec<String>) {
    let mut out = Vec::new();
    let mut bad = Vec::new();
    let dir = notes_dir(false);
    let mut names: Vec<String> = match fs::read_dir(&dir) {
        Ok(rd) => rd
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".json"))
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    for name in names {
        let p = dir.join(&name);
        let parsed = fs::read_to_string(&p)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| NoteRecord::from_value(&v));
        match parsed {
            Some(rec) if format!("{}.json", rec.id) == name => out.push(rec),
            _ => bad.push(name),
        }
    }
    out.sort_by(|a, b| {
        b.modified
            .partial_cmp(&a.modified)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    (out, bad)
}

pub fn remove_file(nid: &str, bypass_gate: bool) -> Result<bool, String> {
    if !bypass_gate {
        if let Some(why) = gate_reason() {
            return Err(why);
        }
    }
    let path = note_path(nid)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("{e}")),
    }
}

pub fn purge_old_deleted(notes: &[NoteRecord], bypass_gate: bool) -> Vec<String> {
    if !bypass_gate && gate_reason().is_some() {
        return Vec::new();
    }
    let now = now_unix();
    let mut gone = Vec::new();
    for d in notes {
        if let Some(del_ts) = d.deleted {
            if now - del_ts > (KEEP_DELETED_DAYS as f64) * 86400.0
                && remove_file(&d.id, bypass_gate).unwrap_or(false)
            {
                gone.push(d.id.clone());
            }
        }
    }
    gone
}

pub fn listing_json(notes: &[NoteRecord], bad: &[String]) -> Value {
    let mut active = Vec::new();
    let mut deleted = Vec::new();
    for d in notes {
        let row = json!({
            "id": d.id,
            "title": d.title(60),
            "text": d.text,
            "colour": d.colour,
            "open": d.open && d.deleted.is_none(),
            "on_top": d.on_top,
            "created": d.created,
            "modified": d.modified,
            "deleted": d.deleted,
        });
        if d.deleted.is_none() {
            active.push(row);
        } else {
            deleted.push(row);
        }
    }
    json!({
        "app": APP,
        "notes": active,
        "recently_deleted": deleted,
        "unreadable": bad,
        "folder": notes_dir(false).to_string_lossy(),
    })
}

/// Format Unix timestamp into `MM/DD/YYYY HH:MM` local time (matching `nfua_common.fmt.datetime`).
pub fn format_datetime(ts: f64) -> String {
    let sec = ts.max(0.0) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&sec, &mut tm);
    }
    format!(
        "{:02}/{:02}/{:04} {:02}:{:02}",
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_year + 1900,
        tm.tm_hour,
        tm.tm_min
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_gate_stops_cleanly_at_user_systemd_and_fails_closed_otherwise() {
        let tmp = PathBuf::from(format!(
            "/tmp/nfua-rust-lab-sticky-gate-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let peer_pid = std::process::id().wrapping_add(1000).max(200);
        let sd_pid = peer_pid.wrapping_add(1);
        let p_peer = tmp.join(peer_pid.to_string());
        let p_sd = tmp.join(sd_pid.to_string());
        fs::create_dir_all(&p_peer).unwrap();
        fs::create_dir_all(&p_sd).unwrap();
        fs::write(p_peer.join("environ"), b"PATH=/usr/bin\0").unwrap();
        fs::write(
            p_peer.join("stat"),
            format!("{peer_pid} (nfua-sticky) S {sd_pid} {sd_pid} {sd_pid}\n"),
        )
        .unwrap();

        fs::write(p_sd.join("stat"), format!("{sd_pid} (systemd) S 1 {sd_pid} {sd_pid}\n")).unwrap();
        fs::write(p_sd.join("cmdline"), b"/usr/lib/systemd/systemd\0--user\0").unwrap();
        let sd_env = p_sd.join("environ");
        fs::write(&sd_env, b"PATH=/usr/bin\0").unwrap();
        fs::set_permissions(&sd_env, fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(peer_gate_in_proc(peer_pid, &tmp), None);

        // Non-systemd unreadable ancestor still fails closed
        fs::write(p_sd.join("stat"), format!("{sd_pid} (sh) S 1 {sd_pid} {sd_pid}\n")).unwrap();
        fs::write(p_sd.join("cmdline"), b"/bin/sh\0").unwrap();
        assert!(peer_gate_in_proc(peer_pid, &tmp).is_some());

        let _ = fs::set_permissions(&sd_env, fs::Permissions::from_mode(0o600));
        let _ = fs::remove_dir_all(&tmp);
    }
}
