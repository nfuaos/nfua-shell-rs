//! Settings (`~/.config/nfua/import/settings.json`), XDG destinations, and validation.

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::{config, paths};
use serde_json::{json, Map, Value};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub const APP: &str = "nfua-import";
pub const CFG_APP: &str = "import";
pub const DISPLAY_NAME: &str = "Import photos and videos";
pub const VERSION: &str = "0.1.0";

pub const DEFAULT_PATTERN: &str = "YYYY-MM-DD Name";
pub const PATTERNS: &[&str] = &[
    "YYYY-MM-DD Name",
    "YYYY/YYYY-MM-DD Name",
    "YYYY/MM/DD Name",
    "Name YYYY-MM-DD",
    "YYYY-MM Name",
];

#[derive(Debug, Clone)]
pub struct Settings {
    pub pictures: String,
    pub videos: String,
    pub pattern: String,
    pub gap_hours: f64,
    pub only_new: bool,
    pub delete_after: bool,
    pub notify: bool,
    pub theme: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            pictures: String::new(),
            videos: String::new(),
            pattern: DEFAULT_PATTERN.to_string(),
            gap_hours: 4.0,
            only_new: true,
            delete_after: false,
            notify: true,
            theme: "follow".to_string(),
        }
    }
}

impl Settings {
    pub fn to_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("pictures".into(), json!(self.pictures));
        m.insert("videos".into(), json!(self.videos));
        m.insert("pattern".into(), json!(self.pattern));
        if (self.gap_hours - self.gap_hours.trunc()).abs() < 1e-9 {
            m.insert("gap_hours".into(), json!(self.gap_hours as i64));
        } else {
            m.insert("gap_hours".into(), json!(self.gap_hours));
        }
        m.insert("only_new".into(), json!(self.only_new));
        m.insert("delete_after".into(), json!(self.delete_after));
        m.insert("notify".into(), json!(self.notify));
        m.insert("theme".into(), json!(self.theme));
        m
    }
}

#[derive(Debug, Clone)]
pub struct Destinations {
    pub photo: PathBuf,
    pub video: PathBuf,
}

impl Destinations {
    pub fn to_json(&self) -> Value {
        json!({
            "photo": self.photo.to_string_lossy(),
            "video": self.video.to_string_lossy(),
        })
    }
}

pub fn settings_path() -> PathBuf {
    paths::config_dir(CFG_APP)
        .unwrap_or_else(|_| paths::home_dir().join(".config/nfua").join(CFG_APP))
        .join("settings.json")
}

pub fn home_real() -> PathBuf {
    let h = paths::home_dir();
    fs::canonicalize(&h).unwrap_or(h)
}

pub fn expand_user(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return home_real().to_string_lossy().into_owned();
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return home_real().join(rest).to_string_lossy().into_owned();
    }
    trimmed.to_string()
}

pub fn short_home(p: &Path) -> String {
    let s = p.to_string_lossy();
    let h = home_real();
    let hs = h.to_string_lossy();
    if s == hs {
        "~".to_string()
    } else if let Some(rest) = s.strip_prefix(&format!("{hs}/")) {
        format!("~/{rest}")
    } else {
        s.into_owned()
    }
}

pub fn validate_pattern(raw: &str) -> Result<String, String> {
    let v = raw.trim().trim_matches('/');
    if v.is_empty() {
        return Err(format!("needs a folder pattern, e.g. {DEFAULT_PATTERN}"));
    }
    if v.chars()
        .any(|c| (c as u32) < 0x20 || matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return Err(
            "a folder pattern cannot hold \\ : * ? \" < > | or control characters".to_string(),
        );
    }
    if v.split('/').any(|p| p.is_empty() || p == "." || p == "..") {
        return Err("no empty, . or .. parts".to_string());
    }
    Ok(v.to_string())
}

pub fn validate_folder(raw: &str) -> Result<String, String> {
    let v = raw.trim();
    if v.is_empty() {
        return Ok(String::new());
    }
    let exp = expand_user(v);
    if !Path::new(&exp).is_absolute() {
        return Err("needs a full path (or empty: the standard folder)".to_string());
    }
    Ok(v.to_string())
}

pub fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "pictures",
        KeySpec::text("", 4096, true, "where photos go (empty: the Pictures folder)"),
    );
    t.insert(
        "videos",
        KeySpec::text("", 4096, true, "where videos go (empty: the Videos folder)"),
    );
    t.insert(
        "pattern",
        KeySpec::text(
            DEFAULT_PATTERN,
            512,
            false,
            "folder made for each group: YYYY YY MM DD Name, / for subfolders (Name empty: the date part only)",
        ),
    );
    t.insert(
        "gap_hours",
        KeySpec::Num {
            default: 4.0,
            min: 0.0,
            max: 720.0,
            help: "a new group starts after this many hours without photos (0: one group per day)"
                .into(),
        },
    );
    t.insert(
        "only_new",
        KeySpec::bool(true, "select only items not imported from this device before"),
    );
    t.insert(
        "delete_after",
        KeySpec::bool(
            false,
            "delete from the device after importing (only items whose copy is verified)",
        ),
    );
    t.insert(
        "notify",
        KeySpec::bool(true, "a notification when an import ends"),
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

pub fn parse_key(key: &str, raw: &Value) -> Result<Value, String> {
    match key {
        "pictures" | "videos" => {
            let s = raw
                .as_str()
                .ok_or_else(|| format!("{key}: needs a full path (or empty: the standard folder)"))?;
            validate_folder(s)
                .map(|v| json!(v))
                .map_err(|e| format!("{key}: {e}"))
        }
        "pattern" => {
            let s = raw
                .as_str()
                .ok_or_else(|| format!("{key}: needs a folder pattern, e.g. {DEFAULT_PATTERN}"))?;
            validate_pattern(s)
                .map(|v| json!(v))
                .map_err(|e| format!("{key}: {e}"))
        }
        "gap_hours" => {
            let v = key_table().parse(key, raw)?;
            if let Some(f) = v.as_f64() {
                if (f - f.trunc()).abs() < 1e-9 {
                    return Ok(json!(f as i64));
                }
            }
            Ok(v)
        }
        _ => key_table().parse(key, raw),
    }
}

pub fn load() -> Settings {
    let raw = config::read(&settings_path());
    from_map(&raw)
}

pub fn from_map(raw: &Map<String, Value>) -> Settings {
    let mut s = Settings::default();
    if let Some(v) = raw.get("pictures").and_then(Value::as_str) {
        if let Ok(ok) = validate_folder(v) {
            s.pictures = ok;
        }
    }
    if let Some(v) = raw.get("videos").and_then(Value::as_str) {
        if let Ok(ok) = validate_folder(v) {
            s.videos = ok;
        }
    }
    if let Some(v) = raw.get("pattern").and_then(Value::as_str) {
        if let Ok(ok) = validate_pattern(v) {
            s.pattern = ok;
        }
    }
    if let Some(v) = raw.get("gap_hours") {
        if let Ok(parsed) = parse_key("gap_hours", v) {
            if let Some(f) = parsed.as_f64() {
                s.gap_hours = f;
            }
        }
    }
    if let Some(v) = raw.get("only_new") {
        if let Ok(Value::Bool(b)) = parse_key("only_new", v) {
            s.only_new = b;
        }
    }
    if let Some(v) = raw.get("delete_after") {
        if let Ok(Value::Bool(b)) = parse_key("delete_after", v) {
            s.delete_after = b;
        }
    }
    if let Some(v) = raw.get("notify") {
        if let Ok(Value::Bool(b)) = parse_key("notify", v) {
            s.notify = b;
        }
    }
    if let Some(v) = raw.get("theme") {
        if let Ok(Value::String(th)) = parse_key("theme", v) {
            s.theme = th;
        }
    }
    s
}

pub fn save(changes: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let mut validated = Map::new();
    for (k, v) in changes {
        validated.insert(k.clone(), parse_key(k, v)?);
    }
    let p = settings_path();
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    config::merge_write(&p, &validated, &[], true)?;
    Ok(validated)
}

/// XDG user folder `PICTURES` or `VIDEOS` from `user-dirs.dirs`, else `~/Pictures` / `~/Videos`.
pub fn user_dir(kind: &str) -> PathBuf {
    let fallback = match kind {
        "PICTURES" => "Pictures",
        "VIDEOS" => "Videos",
        _ => "Pictures",
    };
    let h = home_real();
    let cfg = env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| h.join(".config"));
    let dirs_file = cfg.join("user-dirs.dirs");
    let prefix = format!("XDG_{kind}_DIR");
    if let Ok(text) = fs::read_to_string(dirs_file) {
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix(&prefix) {
                let rest = rest.trim_start();
                if let Some(after_eq) = rest.strip_prefix('=') {
                    let val = after_eq.trim();
                    if val.starts_with('"') && val.ends_with('"') && val.len() >= 2 {
                        let inner = &val[1..val.len() - 1];
                        let resolved = inner.replace("$HOME", &h.to_string_lossy());
                        let cand = PathBuf::from(&resolved);
                        if cand.is_absolute() {
                            let real_c = fs::canonicalize(&cand).unwrap_or_else(|_| cand.clone());
                            if real_c != h {
                                return cand;
                            }
                        }
                    }
                }
            }
        }
    }
    h.join(fallback)
}

pub fn destinations(s: &Settings) -> Destinations {
    let photo = if s.pictures.trim().is_empty() {
        user_dir("PICTURES")
    } else {
        PathBuf::from(expand_user(&s.pictures))
    };
    let video = if s.videos.trim().is_empty() {
        user_dir("VIDEOS")
    } else {
        PathBuf::from(expand_user(&s.videos))
    };
    Destinations { photo, video }
}

pub fn markdown_keys_table() -> String {
    let rows = [
        "| key | values | default | what it does |",
        "|---|---|---|---|",
        "| `pictures` | a full path or empty | `\"\"` | where photos go (empty: the Pictures folder) |",
        "| `videos` | a full path or empty | `\"\"` | where videos go (empty: the Videos folder) |",
        "| `pattern` | a pattern like YYYY-MM-DD Name | `\"YYYY-MM-DD Name\"` | folder made for each group: YYYY YY MM DD Name, / for subfolders (Name empty: the date part only) |",
        "| `gap_hours` | 0..720 | `4` | a new group starts after this many hours without photos (0: one group per day) |",
        "| `only_new` | on/off | `true` | select only items not imported from this device before |",
        "| `delete_after` | on/off | `false` | delete from the device after importing (only items whose copy is verified) |",
        "| `notify` | on/off | `true` | a notification when an import ends |",
        "| `theme` | follow, light, dark | `\"follow\"` | look: follow the apps setting, or light / dark |",
    ];
    rows.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pattern_validation() {
        assert_eq!(validate_pattern("YYYY-MM-DD Name").unwrap(), "YYYY-MM-DD Name");
        assert_eq!(validate_pattern("/YYYY/MM/").unwrap(), "YYYY/MM");
        assert!(validate_pattern("").is_err());
        assert!(validate_pattern("YYYY/../bad").is_err());
        assert!(validate_pattern("bad:name").is_err());
        assert!(validate_pattern("bad*name").is_err());
    }

    #[test]
    fn test_folder_validation() {
        assert_eq!(validate_folder("").unwrap(), "");
        assert_eq!(validate_folder("/tmp/photos").unwrap(), "/tmp/photos");
        assert_eq!(validate_folder("~/Photos").unwrap(), "~/Photos");
        assert!(validate_folder("relative/path").is_err());
    }

    #[test]
    fn malformed_settings_values_fall_back_to_defaults() {
        let raw: Map<String, Value> = serde_json::from_str(
            r#"{"pictures": 42, "videos": "relative/dir", "pattern": null,
                "gap_hours": -5, "only_new": "yes", "delete_after": [true],
                "notify": {}, "theme": 7, "unknown": "x"}"#,
        )
        .unwrap();
        let s = from_map(&raw);
        let d = Settings::default();
        assert_eq!(s.pictures, d.pictures);
        assert_eq!(s.videos, d.videos);
        assert_eq!(s.pattern, d.pattern);
        assert_eq!(s.gap_hours, d.gap_hours);
        assert_eq!(s.only_new, d.only_new);
        assert_eq!(s.delete_after, d.delete_after);
        assert_eq!(s.notify, d.notify);
        assert_eq!(s.theme, d.theme);
        for bad in [json!(1e308), json!(f64::MAX), json!(721), json!("NaN")] {
            assert!(parse_key("gap_hours", &bad).is_err(), "{bad}");
        }
        assert_eq!(from_map(&Map::new()).gap_hours, d.gap_hours);
    }
}
