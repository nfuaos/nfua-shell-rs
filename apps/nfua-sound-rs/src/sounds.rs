//! Desktop event sounds, schemes, and non-blocking event playback
//! matching `nfua-sound/sounds.py` 1:1.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::session;
use serde_json::{Map, Value};

use crate::pa;

pub const DEFAULT_SCHEME: &str = "nfua-default";
const EXTS: &[&str] = &[".wav", ".oga", ".ogg", ".flac"];

pub const CLASSIC_NAMES: &[(&str, &str)] = &[
    ("bell", "Default Beep"),
    ("dialog-error", "Error"),
    ("dialog-warning", "Exclamation"),
    ("dialog-information", "Asterisk"),
    ("device-added", "Device Connect"),
    ("device-removed", "Device Disconnect"),
    ("message-new-instant", "New Text Message Notification"),
    ("message", "Notification"),
    ("complete", "Complete"),
    ("trash-empty", "Empty Trash"),
    ("window-attention", "Window Attention"),
    ("power-plug", "Power Plugged In"),
    ("power-unplug", "Power Unplugged"),
    ("service-login", "Sign In"),
    ("service-logout", "Sign Out"),
    ("screen-capture", "Screen Capture"),
    ("camera-shutter", "Camera Shutter"),
    ("alarm-clock-elapsed", "Alarm"),
    ("phone-incoming-call", "Incoming Call"),
    ("suspend-error", "Suspend Error"),
    ("audio-volume-change", "Volume Change"),
    ("network-connectivity-established", "Network Connected"),
    ("network-connectivity-lost", "Network Disconnected"),
    ("audio-test-signal", "Test Signal"),
];

pub const CORE_EVENTS: &[&str] = &[
    "message",
    "dialog-error",
    "dialog-warning",
    "dialog-information",
    "device-added",
    "device-removed",
    "trash-empty",
    "bell",
    "complete",
    "message-new-instant",
    "window-attention",
    "power-plug",
    "power-unplug",
    "screen-capture",
    "audio-volume-change",
    "service-login",
    "service-logout",
    "audio-test-signal",
];

#[derive(Debug, Clone)]
pub struct SoundSettings {
    pub theme: String,
    pub show_disabled: bool,
    pub show_disconnected: bool,
    pub enable_event_sounds: bool,
    pub sound_scheme: String,
    pub sound_base: String,
    pub sound_overrides: HashMap<String, String>,
}

impl Default for SoundSettings {
    fn default() -> Self {
        Self {
            theme: "follow".to_string(),
            show_disabled: true,
            show_disconnected: true,
            enable_event_sounds: true,
            sound_scheme: DEFAULT_SCHEME.to_string(),
            sound_base: DEFAULT_SCHEME.to_string(),
            sound_overrides: HashMap::new(),
        }
    }
}

pub fn cfg_path() -> PathBuf {
    if let Some(ov) = env::var_os("NFUA_SOUND_CONFIG").filter(|v| !v.is_empty()) {
        return PathBuf::from(ov);
    }
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("sound")
        .join("settings.json")
}

pub fn load_settings() -> SoundSettings {
    let raw = config::read(&cfg_path());
    settings_from_map(&raw)
}

pub fn settings_from_map(raw: &Map<String, Value>) -> SoundSettings {
    let mut s = SoundSettings::default();
    if let Some(v) = raw.get("theme").and_then(Value::as_str) {
        if matches!(v, "follow" | "dark" | "light") {
            s.theme = v.to_string();
        }
    }
    if let Some(v) = raw.get("show_disabled").and_then(Value::as_bool) {
        s.show_disabled = v;
    }
    if let Some(v) = raw.get("show_disconnected").and_then(Value::as_bool) {
        s.show_disconnected = v;
    }
    if let Some(v) = raw.get("enable_event_sounds").and_then(Value::as_bool) {
        s.enable_event_sounds = v;
    }
    if let Some(v) = raw.get("sound_scheme").and_then(Value::as_str) {
        if !v.is_empty() {
            s.sound_scheme = v.to_string();
        }
    }
    if let Some(v) = raw.get("sound_base").and_then(Value::as_str) {
        if !v.is_empty() {
            s.sound_base = v.to_string();
        }
    }
    if let Some(ov) = raw.get("sound_overrides").and_then(Value::as_object) {
        for (k, v) in ov {
            if let Some(sv) = v.as_str() {
                s.sound_overrides.insert(k.clone(), sv.to_string());
            }
        }
    }
    s
}

pub fn save_setting_patch(patch: &Map<String, Value>) {
    let _ = config::merge_write(&cfg_path(), patch, &[], true);
}

pub fn classic_label(eid: &str) -> String {
    for &(id, lbl) in CLASSIC_NAMES {
        if id == eid {
            return lbl.to_string();
        }
    }
    let replaced = eid.replace('-', " ");
    let mut chars = replaced.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
    }
}

pub fn canonical_event(name: &str) -> String {
    let raw = name.trim();
    if raw.is_empty() {
        return String::new();
    }
    let low = raw.to_ascii_lowercase();
    let mapped = match low.as_str() {
        "notification" | "notify" => Some("message"),
        "error" | "critical_stop" | "critical-stop" => Some("dialog-error"),
        "exclamation" | "warning" => Some("dialog-warning"),
        "asterisk" | "information" => Some("dialog-information"),
        "device_connect" | "device-connect" => Some("device-added"),
        "device_disconnect" | "device-disconnect" => Some("device-removed"),
        "empty_trash" | "empty-trash" | "empty_recycle_bin" | "empty-recycle-bin" => {
            Some("trash-empty")
        }
        "default_beep" | "default-beep" => Some("bell"),
        "volume_change" | "volume-change" => Some("audio-volume-change"),
        "screen_capture" => Some("screen-capture"),
        "power_plug" => Some("power-plug"),
        "power_unplug" => Some("power-unplug"),
        "sign_in" => Some("service-login"),
        "sign_out" => Some("service-logout"),
        "test_signal" | "test" => Some("audio-test-signal"),
        _ => None,
    };
    if let Some(m) = mapped {
        return m.to_string();
    }
    for &(eid, label) in CLASSIC_NAMES {
        let ll = label.to_ascii_lowercase();
        if low == eid
            || low == eid.replace('-', "_")
            || low == ll
            || low == ll.replace(' ', "_")
            || low == ll.replace(' ', "-")
        {
            return eid.to_string();
        }
    }
    low.replace('_', "-")
}

pub fn data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(d) = env::var_os("NFUA_SOUND_DATA_DIR").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(d));
    }
    dirs.push(paths::xdg_base(XdgKind::Data).join("sounds"));
    let xdg_dirs =
        env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".to_string());
    for d in xdg_dirs.split(':') {
        if !d.is_empty() {
            let p = PathBuf::from(d).join("sounds");
            if !dirs.contains(&p) {
                dirs.push(p);
            }
        }
    }
    let sys_builtin = PathBuf::from("/usr/lib/nfua/nfua-sound/data/sounds");
    if sys_builtin.is_dir() && !dirs.contains(&sys_builtin) {
        dirs.push(sys_builtin);
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sib = dir.join("data").join("sounds");
            if sib.is_dir() && !dirs.contains(&sib) {
                dirs.push(sib);
            }
        }
    }
    dirs
}

fn parse_index(idx_path: &Path) -> Option<(String, String, Vec<String>)> {
    let text = fs::read_to_string(idx_path).ok()?;
    let mut in_section = false;
    let mut title = None;
    let mut dirs = Vec::new();
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with('[') && l.ends_with(']') {
            in_section = l == "[Sound Theme]";
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some(v) = l.strip_prefix("Name=") {
            title = Some(v.trim().to_string());
        } else if let Some(v) = l.strip_prefix("Directories=") {
            dirs = v
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
    }
    if title.is_none() && dirs.is_empty() {
        return None;
    }
    let folder_name = idx_path
        .parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let title = title.unwrap_or_else(|| folder_name.clone());
    Some((folder_name, title, dirs))
}

pub fn find_theme(name: &str) -> Option<(PathBuf, String, Vec<String>)> {
    for root in data_dirs() {
        if !root.is_dir() {
            continue;
        }
        let Ok(rd) = fs::read_dir(&root) else {
            continue;
        };
        let mut entries: Vec<String> = rd
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        let mut candidates = Vec::new();
        if !name.is_empty() {
            candidates.push(name.to_string());
        }
        candidates.extend(entries);
        let mut seen = HashSet::new();
        for folder in candidates {
            // A theme is one folder name: no separators and no `.` / `..` escapes out of the data dir.
            if folder.is_empty()
                || folder.contains('/')
                || folder == "."
                || folder == ".."
                || !seen.insert(folder.clone())
            {
                continue;
            }
            let idx = root.join(&folder).join("index.theme");
            if !idx.is_file() {
                continue;
            }
            if let Some((_, title, dirs)) = parse_index(&idx) {
                if !name.is_empty() && folder != name && !title.eq_ignore_ascii_case(name) {
                    continue;
                }
                return Some((root.join(&folder), title, dirs));
            }
        }
    }
    None
}

pub fn list_themes() -> Vec<(String, String)> {
    let mut found: BTreeMap<String, String> = BTreeMap::new();
    for root in data_dirs() {
        if !root.is_dir() {
            continue;
        }
        let Ok(rd) = fs::read_dir(&root) else {
            continue;
        };
        let mut entries: Vec<String> = rd
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        for folder in entries {
            if found.contains_key(&folder) {
                continue;
            }
            let idx = root.join(&folder).join("index.theme");
            if !idx.is_file() {
                continue;
            }
            if let Some((_, title, _)) = parse_index(&idx) {
                found.insert(folder, title);
            }
        }
    }
    let mut out: Vec<(String, String)> = found.into_iter().collect();
    out.sort_by(|a, b| {
        let ad = a.0 == DEFAULT_SCHEME;
        let bd = b.0 == DEFAULT_SCHEME;
        bd.cmp(&ad)
            .then_with(|| a.1.to_ascii_lowercase().cmp(&b.1.to_ascii_lowercase()))
    });
    out
}

pub fn available_schemes() -> Vec<(String, String)> {
    let mut schemes = vec![
        (DEFAULT_SCHEME.to_string(), "NFUA Default".to_string()),
        ("none".to_string(), "No Sounds".to_string()),
    ];
    let mut seen: HashSet<String> = [
        DEFAULT_SCHEME.to_string(),
        "none".to_string(),
        "custom".to_string(),
    ]
    .into_iter()
    .collect();
    let themes: HashMap<String, String> = list_themes().into_iter().collect();
    if themes.contains_key("freedesktop") {
        schemes.push(("freedesktop".to_string(), "freedesktop".to_string()));
        seen.insert("freedesktop".to_string());
    }
    let mut sorted: Vec<(String, String)> = themes.into_iter().collect();
    sorted.sort_by(|a, b| a.1.to_ascii_lowercase().cmp(&b.1.to_ascii_lowercase()));
    for (tid, title) in sorted {
        if seen.insert(tid.clone()) {
            schemes.push((tid, title));
        }
    }
    schemes.push(("custom".to_string(), "Custom".to_string()));
    schemes
}

pub fn parse_scheme(value: &str) -> Result<String, String> {
    let v = value.trim();
    if v.is_empty() || v.chars().any(|c| matches!(c, '/' | '\\' | '\0' | '\n' | '\r')) {
        return Err(format!("invalid sound scheme {value:?}"));
    }
    match v.to_ascii_lowercase().as_str() {
        "nfua default" | "nfua-default" | "default" => Ok(DEFAULT_SCHEME.to_string()),
        "no sounds" | "none" | "off" => Ok("none".to_string()),
        "custom" => Ok("custom".to_string()),
        _ => {
            if find_theme(v).is_some() {
                Ok(v.to_string())
            } else {
                let known: Vec<String> = available_schemes().into_iter().map(|(id, _)| id).collect();
                Err(format!(
                    "unknown sound scheme {value:?} (known: {})",
                    known.join(", ")
                ))
            }
        }
    }
}

fn theme_files(theme_id: &str) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    if theme_id.is_empty() || theme_id == "none" {
        return files;
    }
    let Some((folder, _title, dirs)) = find_theme(theme_id) else {
        return files;
    };
    let subdirs = if dirs.is_empty() {
        vec![".".to_string()]
    } else {
        dirs
    };
    for sub in subdirs {
        let p = folder.join(&sub);
        let Ok(rd) = fs::read_dir(&p) else {
            continue;
        };
        let mut names: Vec<String> = rd
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        for n in names {
            let lower = n.to_ascii_lowercase();
            if let Some(ext) = EXTS.iter().find(|e| lower.ends_with(*e)) {
                let stem = n[..n.len() - ext.len()].to_string();
                files
                    .entry(stem)
                    .or_insert_with(|| p.join(&n).to_string_lossy().into_owned());
            }
        }
    }
    files
}

#[derive(Debug, Clone)]
pub struct SoundEventEntry {
    pub label: String,
    pub id: String,
    pub path: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SchemeModel {
    pub scheme: String,
    pub enabled: bool,
    pub events: Vec<SoundEventEntry>,
    pub test_signal: Option<String>,
}

pub fn read_scheme(st: &SoundSettings) -> SchemeModel {
    let scheme = st.sound_scheme.clone();
    let base = if scheme == "custom" {
        st.sound_base.as_str()
    } else {
        scheme.as_str()
    };
    let base_files = theme_files(base);
    let mut files: BTreeMap<String, String> = base_files
        .iter()
        .filter(|(k, _)| !k.starts_with("audio-channel-"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    if scheme == "custom" {
        for (ev, ov) in &st.sound_overrides {
            let cid = canonical_event(ev);
            if cid.is_empty() {
                continue;
            }
            if ov.is_empty() {
                files.remove(&cid);
            } else if Path::new(ov).is_file() {
                files.insert(cid, ov.clone());
            }
        }
    }

    // Every event of the base theme stays listed, also once a custom override cleared it
    // (it then reads "(None)" and can be given a sound again).
    let mut all_ids: Vec<String> = CORE_EVENTS.iter().map(|s| (*s).to_string()).collect();
    let cleared: Vec<String> = if scheme == "custom" {
        st.sound_overrides.keys().map(|k| canonical_event(k)).collect()
    } else {
        Vec::new()
    };
    for k in base_files.keys().chain(files.keys()).chain(cleared.iter()) {
        if !k.is_empty() && !k.starts_with("audio-channel-") && !all_ids.contains(k) {
            all_ids.push(k.clone());
        }
    }

    let mut events: Vec<SoundEventEntry> = all_ids
        .into_iter()
        .map(|eid| SoundEventEntry {
            label: classic_label(&eid),
            path: files.get(&eid).cloned(),
            id: eid,
        })
        .collect();
    events.sort_by(|a, b| a.label.to_ascii_lowercase().cmp(&b.label.to_ascii_lowercase()));

    let fallback_test = theme_files(DEFAULT_SCHEME)
        .get("audio-test-signal")
        .cloned()
        .or_else(|| theme_files("freedesktop").get("audio-test-signal").cloned());
    let test_signal = base_files
        .get("audio-test-signal")
        .cloned()
        .or_else(|| files.get("audio-test-signal").cloned())
        .or_else(|| files.get("bell").cloned())
        .or(fallback_test);

    SchemeModel {
        scheme,
        enabled: st.enable_event_sounds,
        events,
        test_signal,
    }
}

pub fn resolve_event_path(event_name: &str, st: &SoundSettings) -> Option<String> {
    let cid = canonical_event(event_name);
    if cid.is_empty() || !st.enable_event_sounds || st.sound_scheme == "none" {
        return None;
    }
    if st.sound_scheme == "custom" {
        if let Some(ov) = st.sound_overrides.get(&cid) {
            return if !ov.is_empty() && Path::new(ov).is_file() {
                Some(ov.clone())
            } else {
                None
            };
        }
    }
    let base = if st.sound_scheme == "custom" {
        st.sound_base.as_str()
    } else {
        st.sound_scheme.as_str()
    };
    let files = theme_files(base);
    if let Some(p) = files.get(&cid) {
        if Path::new(p).is_file() {
            return Some(p.clone());
        }
    }
    let fallbacks: &[&str] = match cid.as_str() {
        "dialog-error" => &["dialog-warning", "bell"],
        "dialog-warning" => &["bell"],
        "dialog-information" => &["message", "bell"],
        "message" => &["message-new-instant", "dialog-information", "bell"],
        "message-new-instant" => &["message", "bell"],
        "trash-empty" => &["complete"],
        "device-added" | "device-removed" => &["bell"],
        _ => &[],
    };
    for &fb in fallbacks {
        if let Some(p) = files.get(fb) {
            if Path::new(p).is_file() {
                return Some(p.clone());
            }
        }
    }
    None
}

pub fn play_event(name: &str, sink: Option<&str>, st: &SoundSettings, blocking: bool) -> bool {
    let Some(path) = resolve_event_path(name, st) else {
        return false;
    };
    let Some((exe, args)) = pa::play_cmd(&path, sink, None) else {
        return false;
    };
    if blocking {
        return Command::new(exe)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    }
    if let Ok(mut child) = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        true
    } else {
        false
    }
}

/// Tell other programs (XSETTINGS) about the event-sound preferences, only in a real user desktop
/// session (never inside tests, sandboxes, or agent sessions).
pub fn sync_session(enabled: Option<bool>, theme_name: Option<&str>) {
    if pa::sandbox_dir().is_some()
        || paths::in_test()
        || env::var_os("NFUA_SOUND_PACTL").is_some()
        || env::vars().any(|(k, _)| k.starts_with("CLAUDE"))
    {
        return;
    }
    let conf = paths::xdg_base(XdgKind::Config).join(paths::ROOT).join("session").join("config.json");
    sync_session_for(session::Facts::gather(), enabled, theme_name, &conf, |args| {
        Command::new("xfconf-query")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    });
}

/// The old desktop's store is only used while its session manager runs: any `xfconf-query` starts its
/// daemon. Otherwise `nfua-sessiond` publishes the values; it watches `session_conf`.
fn sync_session_for(
    f: session::Facts,
    enabled: Option<bool>,
    theme_name: Option<&str>,
    session_conf: &Path,
    mut xfconf: impl FnMut(&[&str]) -> bool,
) {
    let mut changes = Vec::new();
    if let Some(on) = enabled {
        changes.push(("Net/EnableEventSounds", "bool", on.to_string(), Value::Bool(on)));
    }
    if let Some(tn) = theme_name.filter(|t| !matches!(*t, "" | "none" | "custom")) {
        changes.push(("Net/SoundThemeName", "string", tn.to_string(), Value::from(tn)));
    }
    if changes.is_empty() {
        return;
    }
    if f.old_session {
        for (name, kind, text, _) in &changes {
            let prop = format!("/{name}");
            let set = ["-c", "xsettings", "-p", &prop, "-s", text];
            if !xfconf(&set) {
                xfconf(&["-c", "xsettings", "-p", &prop, "-n", "-t", kind, "-s", text]);
            }
        }
    } else if f.sessiond || f.nfua_desktop {
        let map: Map<String, Value> =
            changes.into_iter().map(|(name, _, _, v)| (format!("xsettings_extra.{name}"), v)).collect();
        if let Err(e) = config::merge_write(session_conf, &map, &[], false) {
            eprintln!("nfua-sound: {e}");
        }
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;

    #[test]
    fn own_session_gets_the_values_without_xfconf_query() {
        let dir = env::temp_dir().join(format!("nfua-sound-session-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let conf = dir.join("config.json");
        let own = session::Facts { sessiond: true, nfua_desktop: true, ..Default::default() };
        let never = |a: &[&str]| -> bool { panic!("xfconf-query {a:?}") };

        sync_session_for(own, None, Some("custom"), &conf, never);
        assert!(!conf.exists(), "nothing to tell");
        sync_session_for(session::Facts::default(), Some(true), None, &conf, never);
        assert!(!conf.exists(), "a foreign session is left alone");

        fs::create_dir_all(&dir).unwrap();
        fs::write(&conf, r#"{"cursor_size": 48, "xsettings_extra": {"Gtk/MenuImages": true}}"#).unwrap();
        sync_session_for(own, Some(false), Some("freedesktop"), &conf, never);
        let now = config::read(&conf);
        assert_eq!(now["cursor_size"], 48);
        let extra = &now["xsettings_extra"];
        assert_eq!(extra["Gtk/MenuImages"], true);
        assert_eq!(extra["Net/EnableEventSounds"], false);
        assert_eq!(extra["Net/SoundThemeName"], "freedesktop");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn old_session_still_uses_its_store() {
        let mut calls = Vec::new();
        let old = session::Facts { old_session: true, ..Default::default() };
        sync_session_for(old, Some(true), None, Path::new("/nonexistent/x"), |a| {
            calls.push(a.join(" "));
            false
        });
        assert_eq!(
            calls,
            [
                "-c xsettings -p /Net/EnableEventSounds -s true",
                "-c xsettings -p /Net/EnableEventSounds -n -t bool -s true",
            ]
        );
    }
}
