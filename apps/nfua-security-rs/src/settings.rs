//! App-local settings (`~/.config/nfua/security/settings.json`) mirroring `nfua_security/settings.py`.
//!
//! Only two keys exist (`dismissed`, `theme`); nothing here touches system configuration.

use nfua_common_rs::config;
use nfua_common_rs::paths;
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

pub const APP: &str = "nfua-security";
pub const CFG_APP: &str = "security";
pub const DISPLAY_NAME: &str = "NFUA Security";
pub const VERSION: &str = "0.1.0";

pub const AREAS: &[&str] = &[
    "firewall",
    "updates",
    "restore",
    "backup",
    "encryption",
    "secureboot",
    "account",
    "firmware",
    "antivirus",
    "mitigations",
];

pub const THEME_CHOICES: &[&str] = &["follow", "light", "dark"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSettings {
    pub dismissed: BTreeMap<String, String>,
    pub theme: String,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            dismissed: BTreeMap::new(),
            theme: "follow".to_string(),
        }
    }
}

pub fn settings_path() -> PathBuf {
    paths::config_dir(CFG_APP)
        .unwrap_or_else(|_| paths::xdg_base(paths::XdgKind::Config).join("nfua").join(CFG_APP))
        .join("settings.json")
}

pub fn is_known_area(area: &str) -> bool {
    AREAS.contains(&area)
}

/// Parse the `dismissed` key from either a JSON object `{area: fingerprint}`,
/// a JSON array of area names, or a comma-separated string `"encryption,secureboot"`.
pub fn parse_dismissed(val: &Value) -> Result<BTreeMap<String, String>, String> {
    match val {
        Value::Object(obj) => {
            let mut out = BTreeMap::new();
            for (k, v) in obj {
                let Some(fp) = v.as_str() else {
                    return Err(format!("unknown area {k:?}"));
                };
                if !is_known_area(k) {
                    return Err(format!("unknown area {k:?}"));
                }
                if fp.is_empty() || fp == "*" {
                    return Err(format!("dismissed {k:?} needs a specific warning fingerprint"));
                }
                out.insert(k.clone(), fp.to_string());
            }
            Ok(out)
        }
        Value::String(s) => {
            let trimmed = s.trim();
            let names: Vec<String> = if trimmed.starts_with('[') {
                serde_json::from_str::<Vec<String>>(trimmed)
                    .map_err(|_| "bad JSON list".to_string())?
            } else if trimmed.starts_with('{') {
                let obj: Value =
                    serde_json::from_str(trimmed).map_err(|_| "bad JSON object".to_string())?;
                return parse_dismissed(&obj);
            } else {
                trimmed
                    .split(',')
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect()
            };
            parse_area_list(&names)
        }
        Value::Array(arr) => {
            let mut names = Vec::with_capacity(arr.len());
            for el in arr {
                let Some(s) = el.as_str() else {
                    return Err("needs a list of areas".to_string());
                };
                let t = s.trim();
                if !t.is_empty() {
                    names.push(t.to_string());
                }
            }
            parse_area_list(&names)
        }
        _ => Err("needs a list of areas or a JSON object".to_string()),
    }
}

fn parse_area_list(names: &[String]) -> Result<BTreeMap<String, String>, String> {
    let mut bad = Vec::new();
    let mut out = BTreeMap::new();
    for n in names {
        let t = n.trim();
        if t.is_empty() {
            continue;
        }
        if !is_known_area(t) {
            bad.push(t.to_string());
        } else {
            out.insert(t.to_string(), "*".to_string());
        }
    }
    if !bad.is_empty() {
        return Err(format!(
            "unknown: {} (known: {})",
            bad.join(", "),
            AREAS.join(", ")
        ));
    }
    Ok(out)
}

pub fn parse_theme(val: &Value) -> Result<String, String> {
    let Some(s) = val.as_str() else {
        return Err(format!("must be one of: {}", THEME_CHOICES.join(", ")));
    };
    let lower = s.trim().to_ascii_lowercase();
    for &c in THEME_CHOICES {
        if c == lower {
            return Ok(c.to_string());
        }
    }
    Err(format!("must be one of: {}", THEME_CHOICES.join(", ")))
}

pub fn resolve_dismissed_value(
    val: &Value,
    mut resolve_area: impl FnMut(&str) -> Option<String>,
) -> Result<Value, String> {
    let map = parse_dismissed(val)?;
    let mut obj = Map::new();
    for (area, fp) in map {
        if fp == "*" {
            if let Some(concrete) = resolve_area(&area) {
                obj.insert(area, Value::String(concrete));
            }
        } else {
            obj.insert(area, Value::String(fp));
        }
    }
    Ok(Value::Object(obj))
}

pub fn parse_key(key: &str, val: &Value) -> Result<Value, String> {
    match key {
        "dismissed" => {
            let map = parse_dismissed(val).map_err(|e| format!("dismissed: {e}"))?;
            let obj: Map<String, Value> = map
                .into_iter()
                .map(|(k, v)| (k, Value::String(v)))
                .collect();
            Ok(Value::Object(obj))
        }
        "theme" => {
            let t = parse_theme(val).map_err(|e| format!("theme: {e}"))?;
            Ok(Value::String(t))
        }
        _ => Err(format!("unknown key {key:?} (known: dismissed, theme)")),
    }
}

pub fn load() -> AppSettings {
    let raw = config::read(&settings_path());
    let dismissed = raw
        .get("dismissed")
        .and_then(|v| parse_dismissed(v).ok())
        .unwrap_or_default();
    let theme_val = raw
        .get("theme")
        .and_then(|v| parse_theme(v).ok())
        .unwrap_or_else(|| "follow".to_string());
    AppSettings {
        dismissed,
        theme: theme_val,
    }
}

pub fn effective_map() -> Map<String, Value> {
    let st = load();
    let dis: Map<String, Value> = st
        .dismissed
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    let mut m = Map::new();
    m.insert("dismissed".into(), Value::Object(dis));
    m.insert("theme".into(), Value::String(st.theme));
    m
}

/// Validate and atomically merge-write changes (caller must verify safety gate first).
pub fn save_changes(changes: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let mut validated = Map::new();
    let mut errs = Vec::new();
    for (k, v) in changes {
        match parse_key(k, v) {
            Ok(parsed) => {
                validated.insert(k.clone(), parsed);
            }
            Err(e) => errs.push(e),
        }
    }
    if !errs.is_empty() {
        return Err(errs.join("; "));
    }
    let path = settings_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create config dir: {e}"))?;
    }
    config::merge_write(&path, &validated, &[], true)
        .map_err(|e| format!("save settings: {e}"))?;
    Ok(validated)
}

pub fn save_dismissed(dismissed: &BTreeMap<String, String>) -> Result<(), String> {
    let obj: Map<String, Value> = dismissed
        .iter()
        .map(|(k, v)| (k.clone(), Value::String(v.clone())))
        .collect();
    let mut changes = Map::new();
    changes.insert("dismissed".into(), Value::Object(obj));
    save_changes(&changes)?;
    Ok(())
}

pub fn save_theme(theme_key: &str) -> Result<(), String> {
    let mut changes = Map::new();
    changes.insert("theme".into(), Value::String(theme_key.to_string()));
    save_changes(&changes)?;
    Ok(())
}

pub fn resolved_theme_mode(setting: &str) -> ThemeMode {
    match setting {
        "light" => ThemeMode::Light,
        "dark" => ThemeMode::Dark,
        _ => theme::current_theme().mode(ThemeTarget::Apps),
    }
}

pub fn status_theme_fields(setting: &str) -> Map<String, Value> {
    let mode = resolved_theme_mode(setting);
    let mut m = Map::new();
    m.insert("theme".into(), json!(mode.as_str()));
    m.insert("theme_which".into(), json!("apps"));
    m.insert("theme_has_light".into(), json!(true));
    m.insert("theme_setting".into(), json!(setting));
    m
}

pub fn stopped_state() -> Map<String, Value> {
    let st = load();
    let mut m = Map::new();
    m.insert("visible".into(), json!(false));
    for (k, v) in status_theme_fields(&st.theme) {
        m.insert(k, v);
    }
    m
}

pub fn markdown_table() -> String {
    [
        "| key | values | default | what it does |",
        "|---|---|---|---|",
        "| `dismissed` | AREAS | `{}` | yellow warnings the user dismissed: areas (e.g. encryption,secureboot); shown as dismissed, not counted on the home page. A red one is never hidden; a changed warning shows again |",
        "| `theme` | follow, light, dark | `\"follow\"` | look: follow the apps setting, or light / dark |",
    ]
    .join("\n")
}

pub fn keys_json() -> Value {
    json!({
        "dismissed": {
            "kind": "custom",
            "default": {},
            "takes": "AREAS",
            "help": "yellow warnings the user dismissed: areas (e.g. encryption,secureboot); shown as dismissed, not counted on the home page. A red one is never hidden; a changed warning shows again"
        },
        "theme": {
            "kind": "word",
            "default": "follow",
            "choices": ["follow", "light", "dark"],
            "takes": "follow, light, dark",
            "help": "look: follow the apps setting, or light / dark"
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_dismissed_variants() {
        let a = parse_dismissed(&json!("encryption,secureboot")).unwrap();
        assert_eq!(a.get("encryption").map(String::as_str), Some("*"));
        assert_eq!(a.get("secureboot").map(String::as_str), Some("*"));
        assert_eq!(a.len(), 2);

        let empty = parse_dismissed(&json!("")).unwrap();
        assert!(empty.is_empty());

        let obj = parse_dismissed(&json!({"firewall": "warn:Off"})).unwrap();
        assert_eq!(obj.get("firewall").map(String::as_str), Some("warn:Off"));

        assert!(parse_dismissed(&json!("nonsense")).is_err());
        assert!(parse_dismissed(&json!({"badarea": "*"})).is_err());
        assert!(parse_dismissed(&json!({"firewall": "*"})).is_err());
        let resolved = resolve_dismissed_value(&json!("firewall,updates"), |a| Some(format!("warn:{a}"))).unwrap();
        assert_eq!(resolved, json!({"firewall": "warn:firewall", "updates": "warn:updates"}));
    }

    #[test]
    fn test_parse_theme() {
        assert_eq!(parse_theme(&json!("light")).unwrap(), "light");
        assert_eq!(parse_theme(&json!("DARK")).unwrap(), "dark");
        assert_eq!(parse_theme(&json!("follow")).unwrap(), "follow");
        assert!(parse_theme(&json!("blue")).is_err());
    }
}
