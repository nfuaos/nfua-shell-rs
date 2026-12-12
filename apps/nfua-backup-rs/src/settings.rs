//! Settings schema, defaults, validation, sources, and standard excludes mirroring `nfua_backup.settings`.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::{config, paths};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::safety;

pub const APP: &str = "nfua-backup";
pub const CFG_APP: &str = "backup";
pub const DISPLAY_NAME: &str = "Backup and Restore";
pub const VERSION: &str = "0.1.0";
pub const FOLDER: &str = "NFUA Backup";

pub const MY_FILES: &[&str] = &[
    "Documents",
    "Pictures",
    "Music",
    "Videos",
    "Desktop",
    "Downloads",
];

pub const DAYS: &[&str] = &["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
pub const DAY_NAMES: &[&str] = &[
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

pub const SETTINGS_ITEMS: &[&str] = &[
    ".config",
    ".local/share/applications",
    ".local/share/fonts",
    ".bashrc",
    ".profile",
    ".bash_aliases",
    ".xsessionrc",
    ".gitconfig",
];

pub const SETTINGS_EXTRA: &[(&str, &str, &str)] = &[
    ("keyrings", ".local/share/keyrings", "Saved passwords (keyrings)"),
    ("ssh", ".ssh", "SSH keys"),
    ("gnupg", ".gnupg", "GnuPG keys"),
    ("mozilla", ".mozilla", "Firefox profiles"),
    ("thunderbird", ".thunderbird", "Thunderbird profiles"),
];

pub const DEFAULT_EXCLUDES: &[&str] = &[
    "/.cache/",
    "/.local/share/Trash/",
    "/.thumbnails/",
    "/.local/share/Steam/",
    "/.steam/",
    "steamapps/",
    "/.var/app/*/cache/",
    "/.local/share/containers/",
    "/.local/share/gnome-boxes/",
    "/VirtualBox VMs/",
    "/.local/share/libvirt/",
    "*.vdi",
    "*.vmdk",
    "*.qcow2",
    "*.vhd",
    "*.vhdx",
    "node_modules/",
    "__pycache__/",
    "/.npm/",
    "/.cargo/registry/",
    "/.rustup/",
    "/.gradle/caches/",
    "Cache/",
    "Code Cache/",
    "GPUCache/",
    "ShaderCache/",
    "GrShaderCache/",
    "/.config/*/Crash Reports/",
    "/.local/share/recently-used.xbel",
    "/.local/share/nfua/clipboard/",
    "/.local/share/nfua/eventviewer/",
    "/.xsession-errors*",
    "*.tmp",
    "*.swp",
    "*~",
];

/// Sensitive NFUA config files excluded from default unencrypted `folders` backups.
pub const UNENCRYPTED_SECRET_EXCLUDES: &[&str] = &[
    "/.local/share/nfua/clipboard/",
    "/.local/share/nfua/eventviewer/",
    "/.config/nfua/actioncenter/home-assistant.json",
    "/.config/nfua/taskbar/calendars.json",
];

pub const SCHEDULE_KEYS: &[&str] = &["schedule", "schedule_time", "schedule_day"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupSettings {
    pub kind: String,
    pub target: String,
    pub my_files: Vec<String>,
    pub settings: bool,
    pub settings_extra: Vec<String>,
    pub everything: bool,
    pub custom: Vec<String>,
    pub excludes: Vec<String>,
    pub keep_last: i64,
    pub keep_daily: i64,
    pub keep_weekly: i64,
    pub keep_monthly: i64,
    pub schedule: String,
    pub schedule_time: String,
    pub schedule_day: String,
    pub wait_minutes: i64,
    pub notify: bool,
    pub theme: String,
}

impl Default for BackupSettings {
    fn default() -> Self {
        Self {
            kind: "folders".to_string(),
            target: String::new(),
            my_files: MY_FILES.iter().map(|s| (*s).to_string()).collect(),
            settings: true,
            settings_extra: Vec::new(),
            everything: false,
            custom: Vec::new(),
            excludes: Vec::new(),
            keep_last: 10,
            keep_daily: 7,
            keep_weekly: 4,
            keep_monthly: 12,
            schedule: "off".to_string(),
            schedule_time: "19:00".to_string(),
            schedule_day: "mon".to_string(),
            wait_minutes: 120,
            notify: true,
            theme: "follow".to_string(),
        }
    }
}

impl BackupSettings {
    pub fn to_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("kind".into(), json!(self.kind));
        m.insert("target".into(), json!(self.target));
        m.insert("my_files".into(), json!(self.my_files));
        m.insert("settings".into(), json!(self.settings));
        m.insert("settings_extra".into(), json!(self.settings_extra));
        m.insert("everything".into(), json!(self.everything));
        m.insert("custom".into(), json!(self.custom));
        m.insert("excludes".into(), json!(self.excludes));
        m.insert("keep_last".into(), json!(self.keep_last));
        m.insert("keep_daily".into(), json!(self.keep_daily));
        m.insert("keep_weekly".into(), json!(self.keep_weekly));
        m.insert("keep_monthly".into(), json!(self.keep_monthly));
        m.insert("schedule".into(), json!(self.schedule));
        m.insert("schedule_time".into(), json!(self.schedule_time));
        m.insert("schedule_day".into(), json!(self.schedule_day));
        m.insert("wait_minutes".into(), json!(self.wait_minutes));
        m.insert("notify".into(), json!(self.notify));
        m.insert("theme".into(), json!(self.theme));
        m
    }
}

/// Validate `HH:MM` (24-hour time) and normalize to zero-padded `HH:MM`.
pub fn parse_hhmm(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let Some((h_str, m_str)) = trimmed.split_once(':') else {
        return Err("needs a time HH:MM (24 hours)".to_string());
    };
    if h_str.is_empty() || h_str.len() > 2 || m_str.len() != 2 {
        return Err("needs a time HH:MM (24 hours)".to_string());
    }
    if !h_str.bytes().all(|b| b.is_ascii_digit()) || !m_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err("needs a time HH:MM (24 hours)".to_string());
    }
    let h: u32 = h_str
        .parse()
        .map_err(|_| "needs a time HH:MM (24 hours)".to_string())?;
    let m: u32 = m_str
        .parse()
        .map_err(|_| "needs a time HH:MM (24 hours)".to_string())?;
    if h > 23 || m > 59 {
        return Err("needs a time HH:MM (24 hours)".to_string());
    }
    Ok(format!("{h:02}:{m:02}"))
}

/// Validate `settings_extra` list items.
pub fn validate_extras(items: &[String]) -> Result<Vec<String>, String> {
    let known: Vec<&str> = SETTINGS_EXTRA.iter().map(|(k, _, _)| *k).collect();
    let bad: Vec<&str> = items
        .iter()
        .map(String::as_str)
        .filter(|x| !known.contains(x))
        .collect();
    if !bad.is_empty() {
        return Err(format!(
            "unknown: {} (known: {})",
            bad.join(", "),
            known.join(", ")
        ));
    }
    Ok(items.to_vec())
}

/// Build the full `KeyTable` mirroring `nfua_backup.settings.KEYS`.
pub fn key_table() -> KeyTable {
    let extra_names: Vec<&str> = SETTINGS_EXTRA.iter().map(|(k, _, _)| *k).collect();
    let extra_help = format!("extra settings: {}", extra_names.join(", "));
    let mut t = KeyTable::new();
    t.insert(
        "kind",
        KeySpec::word(
            "folders",
            &["folders", "encrypted"],
            "backup type: plain folders (default) or encrypted (restic; the password is kept in the keyring)",
        ),
    );
    t.insert(
        "target",
        KeySpec::text(
            "",
            4096,
            true,
            "the folder or drive the backups go to (empty: not chosen yet)",
        ),
    );
    t.insert(
        "my_files",
        KeySpec::Names {
            default: MY_FILES.iter().map(|s| (*s).to_string()).collect(),
            most: 512,
            max_len: 4096,
            help: "folders of the home folder under \"My files\"".into(),
        },
    );
    t.insert(
        "settings",
        KeySpec::bool(
            true,
            "back up settings (~/.config and the sign-in dot-files)",
        ),
    );
    t.insert(
        "settings_extra",
        KeySpec::Names {
            default: Vec::new(),
            most: 64,
            max_len: 128,
            help: extra_help,
        },
    );
    t.insert(
        "everything",
        KeySpec::bool(
            false,
            "back up the whole home folder (with the standard excludes)",
        ),
    );
    t.insert(
        "custom",
        KeySpec::Names {
            default: Vec::new(),
            most: 512,
            max_len: 4096,
            help: "more folders (any path)".into(),
        },
    );
    t.insert(
        "excludes",
        KeySpec::Names {
            default: Vec::new(),
            most: 512,
            max_len: 4096,
            help: "own exclude patterns (rsync form: name, dir/, /from-home, *.ext)".into(),
        },
    );
    t.insert(
        "keep_last",
        KeySpec::int(10, 1, 1000, "always keep the newest N versions"),
    );
    t.insert(
        "keep_daily",
        KeySpec::int(7, 0, 3650, "and one a day for N days"),
    );
    t.insert(
        "keep_weekly",
        KeySpec::int(4, 0, 520, "and one a week for N weeks"),
    );
    t.insert(
        "keep_monthly",
        KeySpec::int(12, 0, 1200, "and one a month for N months"),
    );
    t.insert(
        "schedule",
        KeySpec::word(
            "off",
            &["off", "hourly", "daily", "weekly"],
            "back up on its own (a user timer)",
        ),
    );
    t.insert(
        "schedule_time",
        KeySpec::text("19:00", 16, false, "time of the daily / weekly backup"),
    );
    t.insert(
        "schedule_day",
        KeySpec::word("mon", DAYS, "day of the weekly backup"),
    );
    t.insert(
        "wait_minutes",
        KeySpec::int(
            120,
            0,
            1440,
            "a scheduled backup waits this long for the drive, Game Mode or power saving to end",
        ),
    );
    t.insert(
        "notify",
        KeySpec::bool(true, "a notification when a backup ends or fails"),
    );
    t.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "light", "dark"],
            "look: follow the apps setting, or light / dark",
        ),
    );
    t
}

/// Validate a single key/value pair with custom checks for `schedule_time` and `settings_extra`.
pub fn parse_key(table: &KeyTable, key: &str, raw: &Value) -> Result<Value, String> {
    let parsed = table.parse(key, raw)?;
    match key {
        "schedule_time" => {
            let s = parsed
                .as_str()
                .ok_or_else(|| "needs a time HH:MM (24 hours)".to_string())?;
            Ok(Value::String(parse_hhmm(s)?))
        }
        "settings_extra" => {
            let arr = parsed
                .as_array()
                .ok_or_else(|| "settings_extra must be a list".to_string())?;
            let items: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect();
            let valid = validate_extras(&items)?;
            Ok(json!(valid))
        }
        _ => Ok(parsed),
    }
}

/// `~/.config/nfua/backup/settings.json`.
pub fn settings_path() -> PathBuf {
    paths::config_dir(CFG_APP)
        .unwrap_or_else(|_| paths::xdg_base(paths::XdgKind::Config).join("nfua").join(CFG_APP))
        .join("settings.json")
}

/// `~/.config/nfua/backup/drive.json`.
pub fn drive_path() -> PathBuf {
    paths::config_dir(CFG_APP)
        .unwrap_or_else(|_| paths::xdg_base(paths::XdgKind::Config).join("nfua").join(CFG_APP))
        .join("drive.json")
}

/// `~/.local/state/nfua/backup`.
pub fn state_dir() -> PathBuf {
    paths::app_dir(paths::XdgKind::State, CFG_APP)
        .unwrap_or_else(|_| paths::xdg_base(paths::XdgKind::State).join("nfua").join(CFG_APP))
}

/// `~/.cache/nfua/backup`.
pub fn cache_dir() -> PathBuf {
    paths::cache_dir(CFG_APP)
        .unwrap_or_else(|_| paths::xdg_base(paths::XdgKind::Cache).join("nfua").join(CFG_APP))
}

/// Effective home directory (`realpath($HOME)`).
pub fn home() -> PathBuf {
    safety::realpath_lenient(&paths::home_dir())
}

/// Expand leading `~` or `~/...` against `home()`.
pub fn expand_user(raw: &str) -> PathBuf {
    if raw == "~" {
        return home();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home().join(rest);
    }
    PathBuf::from(raw)
}

/// Load effective settings (defaults + valid file keys; invalid values fall back to default).
pub fn load() -> BackupSettings {
    let table = key_table();
    let raw = config::read(&settings_path());
    let eff = table.effective(&raw);
    let mut s = BackupSettings::default();

    if let Some(v) = eff.get("kind").and_then(Value::as_str) {
        s.kind = v.to_string();
    }
    if let Some(v) = eff.get("target").and_then(Value::as_str) {
        s.target = v.to_string();
    }
    if let Some(arr) = eff.get("my_files").and_then(Value::as_array) {
        s.my_files = arr
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
    }
    if let Some(v) = eff.get("settings").and_then(Value::as_bool) {
        s.settings = v;
    }
    if let Some(arr) = eff.get("settings_extra").and_then(Value::as_array) {
        let items: Vec<String> = arr
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        if let Ok(valid) = validate_extras(&items) {
            s.settings_extra = valid;
        }
    }
    if let Some(v) = eff.get("everything").and_then(Value::as_bool) {
        s.everything = v;
    }
    if let Some(arr) = eff.get("custom").and_then(Value::as_array) {
        s.custom = arr
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
    }
    if let Some(arr) = eff.get("excludes").and_then(Value::as_array) {
        s.excludes = arr
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
    }
    if let Some(v) = eff.get("keep_last").and_then(Value::as_i64) {
        s.keep_last = v;
    }
    if let Some(v) = eff.get("keep_daily").and_then(Value::as_i64) {
        s.keep_daily = v;
    }
    if let Some(v) = eff.get("keep_weekly").and_then(Value::as_i64) {
        s.keep_weekly = v;
    }
    if let Some(v) = eff.get("keep_monthly").and_then(Value::as_i64) {
        s.keep_monthly = v;
    }
    if let Some(v) = eff.get("schedule").and_then(Value::as_str) {
        s.schedule = v.to_string();
    }
    if let Some(v) = eff.get("schedule_time").and_then(Value::as_str) {
        if let Ok(norm) = parse_hhmm(v) {
            s.schedule_time = norm;
        }
    }
    if let Some(v) = eff.get("schedule_day").and_then(Value::as_str) {
        s.schedule_day = v.to_string();
    }
    if let Some(v) = eff.get("wait_minutes").and_then(Value::as_i64) {
        s.wait_minutes = v;
    }
    if let Some(v) = eff.get("notify").and_then(Value::as_bool) {
        s.notify = v;
    }
    if let Some(v) = eff.get("theme").and_then(Value::as_str) {
        s.theme = v.to_string();
    }
    s
}

/// Validate and atomically save a set of settings changes (all-or-nothing).
pub fn save(changes: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let table = key_table();
    let mut vals = Map::new();
    for (k, v) in changes {
        let parsed = parse_key(&table, k, v)?;
        vals.insert(k.clone(), parsed);
    }
    let p = settings_path();
    safety::check_write(&p)?;
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    config::merge_write(&p, &vals, &[], true)?;
    Ok(vals)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BackupSource {
    pub kind: String, // "home" | "root"
    pub path: String,
}

/// Compute backup sources `(kind, path)` matching `nfua_backup.settings.sources`.
pub fn sources(s: &BackupSettings, home_dir: Option<&Path>) -> Vec<BackupSource> {
    let h = home_dir
        .map(safety::realpath_lenient)
        .unwrap_or_else(home);
    let mut out: Vec<BackupSource> = Vec::new();
    if s.everything {
        out.push(BackupSource {
            kind: "home".into(),
            path: String::new(),
        });
    } else {
        for n in &s.my_files {
            out.push(BackupSource {
                kind: "home".into(),
                path: n.trim_matches('/').to_string(),
            });
        }
        if s.settings {
            for &x in SETTINGS_ITEMS {
                out.push(BackupSource {
                    kind: "home".into(),
                    path: x.to_string(),
                });
            }
            for x in &s.settings_extra {
                if let Some((_, rel, _)) = SETTINGS_EXTRA.iter().find(|(k, _, _)| *k == x.as_str())
                {
                    out.push(BackupSource {
                        kind: "home".into(),
                        path: (*rel).to_string(),
                    });
                }
            }
        }
    }
    for c in &s.custom {
        let p = safety::realpath_lenient(&expand_user(c));
        if p == h {
            out.push(BackupSource {
                kind: "home".into(),
                path: String::new(),
            });
        } else if let Ok(rel) = p.strip_prefix(&h) {
            let rel_s = rel.to_string_lossy().to_string();
            out.push(BackupSource {
                kind: "home".into(),
                path: if rel_s == "." { String::new() } else { rel_s },
            });
        } else {
            out.push(BackupSource {
                kind: "root".into(),
                path: p.to_string_lossy().to_string(),
            });
        }
    }
    let has_all_home = out.iter().any(|x| x.kind == "home" && x.path.is_empty());
    if has_all_home {
        out.retain(|x| x.kind == "root");
        out.push(BackupSource {
            kind: "home".into(),
            path: String::new(),
        });
    }
    let mut seen: HashSet<BackupSource> = HashSet::new();
    let mut res = Vec::new();
    for x in out {
        if seen.insert(x.clone()) {
            res.push(x);
        }
    }
    res
}

/// Filter `src` to only paths that currently exist (`lstat` succeeds, matching `os.path.lexists`).
pub fn present_sources(src: &[BackupSource], home_dir: Option<&Path>) -> Vec<BackupSource> {
    let h = home_dir
        .map(safety::realpath_lenient)
        .unwrap_or_else(home);
    let mut out = Vec::new();
    for s in src {
        let full = if s.kind == "home" {
            if s.path.is_empty() {
                h.clone()
            } else {
                h.join(&s.path)
            }
        } else {
            PathBuf::from(&s.path)
        };
        if fs::symlink_metadata(&full).is_ok() {
            out.push(s.clone());
        }
    }
    out
}

/// Standard excludes + unencrypted secret excludes (when `kind != "encrypted"`) + user custom excludes.
pub fn excludes(s: &BackupSettings) -> Vec<String> {
    let mut out: Vec<String> = DEFAULT_EXCLUDES.iter().map(|x| (*x).to_string()).collect();
    if s.kind != "encrypted" {
        for &x in UNENCRYPTED_SECRET_EXCLUDES {
            if !out.iter().any(|e| e == x) {
                out.push(x.to_string());
            }
        }
    }
    for x in &s.excludes {
        if !x.trim().is_empty() {
            out.push(x.clone());
        }
    }
    out
}
