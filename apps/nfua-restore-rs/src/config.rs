//! System settings reader & validator (`/etc/nfua-restore/restore.json`).
//!
//! Mirrors `nfua_restore/config.py` with exact defaults, bounds, protected paths, and parsing.

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::names::{self, Invalid};

pub const SCHEDULES: &[&str] = &["none", "daily", "weekly"];
pub const PROTECTED: &[&str] = &[
    "/",
    "/etc",
    "/usr",
    "/var",
    "/var/lib",
    "/var/lib/dpkg",
    "/boot",
    "/usr/bin",
    "/usr/lib",
    "/usr/sbin",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreConfig {
    pub enabled: bool,
    pub keep_count: i64,
    pub max_percent: i64,
    pub floor_gb: i64,
    pub schedule: String,
    pub auto_before_changes: bool,
    pub rate_minutes: i64,
    pub extra_excludes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Default for RestoreConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            keep_count: 10,
            max_percent: 10,
            floor_gb: 15,
            schedule: "none".into(),
            auto_before_changes: true,
            rate_minutes: 30,
            extra_excludes: Vec::new(),
            error: None,
        }
    }
}

impl RestoreConfig {
    pub fn to_json_map(&self, include_error: bool) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("enabled".into(), json!(self.enabled));
        m.insert("keep_count".into(), json!(self.keep_count));
        m.insert("max_percent".into(), json!(self.max_percent));
        m.insert("floor_gb".into(), json!(self.floor_gb));
        m.insert("schedule".into(), json!(self.schedule));
        m.insert("auto_before_changes".into(), json!(self.auto_before_changes));
        m.insert("rate_minutes".into(), json!(self.rate_minutes));
        m.insert("extra_excludes".into(), json!(self.extra_excludes));
        if include_error {
            if let Some(ref e) = self.error {
                m.insert("error".into(), json!(e));
            }
        }
        m
    }

    pub fn apply_checked(&mut self, checked: &Map<String, Value>) {
        self.error = None;
        if let Some(v) = checked.get("enabled").and_then(Value::as_bool) {
            self.enabled = v;
        }
        if let Some(v) = checked.get("keep_count").and_then(Value::as_i64) {
            self.keep_count = v;
        }
        if let Some(v) = checked.get("max_percent").and_then(Value::as_i64) {
            self.max_percent = v;
        }
        if let Some(v) = checked.get("floor_gb").and_then(Value::as_i64) {
            self.floor_gb = v;
        }
        if let Some(v) = checked.get("schedule").and_then(Value::as_str) {
            self.schedule = v.to_string();
        }
        if let Some(v) = checked.get("auto_before_changes").and_then(Value::as_bool) {
            self.auto_before_changes = v;
        }
        if let Some(v) = checked.get("rate_minutes").and_then(Value::as_i64) {
            self.rate_minutes = v;
        }
        if let Some(arr) = checked.get("extra_excludes").and_then(Value::as_array) {
            self.extra_excludes = arr
                .iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect();
        }
    }
}

pub fn config_path(root: &str) -> PathBuf {
    let trimmed = root.trim_end_matches('/');
    if trimmed.is_empty() {
        PathBuf::from(names::CONF_FILE)
    } else {
        PathBuf::from(format!("{trimmed}{}", names::CONF_FILE))
    }
}

pub fn known_keys() -> &'static [&'static str] {
    &[
        "auto_before_changes",
        "enabled",
        "extra_excludes",
        "floor_gb",
        "keep_count",
        "max_percent",
        "rate_minutes",
        "schedule",
    ]
}

fn limit_for(key: &str) -> Option<(i64, i64)> {
    match key {
        "keep_count" => Some((1, 100)),
        "max_percent" => Some((0, 90)),
        "floor_gb" => Some((1, 10_000)),
        "rate_minutes" => Some((0, 10_080)),
        _ => None,
    }
}

/// Validate a map of setting changes, returning cleaned values.
pub fn check(settings: &Map<String, Value>) -> Result<Map<String, Value>, Invalid> {
    let mut out = Map::new();
    for (k, v) in settings {
        if !known_keys().contains(&k.as_str()) {
            let preview: String = k.chars().take(40).collect();
            return Err(Invalid(format!("unknown setting '{preview}'")));
        }
        match k.as_str() {
            "enabled" | "auto_before_changes" => {
                let Some(b) = v.as_bool() else {
                    return Err(Invalid(format!("{k} must be true or false")));
                };
                out.insert(k.clone(), json!(b));
            }
            "keep_count" | "max_percent" | "floor_gb" | "rate_minutes" => {
                let Some((lo, hi)) = limit_for(k) else {
                    return Err(Invalid(format!("unknown setting '{k}'")));
                };
                let Some(n) = v.as_i64() else {
                    return Err(Invalid(format!(
                        "{k} must be a whole number from {lo} to {hi}"
                    )));
                };
                if n < lo || n > hi {
                    return Err(Invalid(format!(
                        "{k} must be a whole number from {lo} to {hi}"
                    )));
                }
                out.insert(k.clone(), json!(n));
            }
            "schedule" => {
                let Some(s) = v.as_str() else {
                    return Err(Invalid(format!(
                        "schedule must be one of {}",
                        SCHEDULES.join(", ")
                    )));
                };
                if !SCHEDULES.contains(&s) {
                    return Err(Invalid(format!(
                        "schedule must be one of {}",
                        SCHEDULES.join(", ")
                    )));
                }
                out.insert(k.clone(), json!(s));
            }
            "extra_excludes" => {
                let Some(arr) = v.as_array() else {
                    return Err(Invalid("extra_excludes must be a list of folders".into()));
                };
                if arr.len() > 100 {
                    return Err(Invalid("extra_excludes must be a list of folders".into()));
                }
                let mut clean = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(p) = item.as_str() else {
                        return Err(Invalid("not a plain absolute folder".into()));
                    };
                    if !p.starts_with('/')
                        || p.contains('\n')
                        || p.len() > 400
                        || p.chars().any(|c| matches!(c, '*' | '?' | '[' | '\\'))
                        || p.split('/').any(|seg| seg == "..")
                    {
                        let preview: String = p.chars().take(40).collect();
                        return Err(Invalid(format!("not a plain absolute folder: '{preview}'")));
                    }
                    let segs: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
                    let norm = format!("/{}", segs.join("/"));
                    if PROTECTED
                        .iter()
                        .any(|prot| norm == *prot || (*prot != "/" && norm.starts_with(&format!("{prot}/"))))
                    {
                        return Err(Invalid(format!(
                            "{norm} cannot be left out of a restore point"
                        )));
                    }
                    clean.push(norm);
                }
                out.insert(k.clone(), json!(clean));
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Parse `KEY=VALUE` from CLI into a JSON `Value`.
pub fn parse_value(key: &str, text: &str) -> Result<Value, Invalid> {
    if !known_keys().contains(&key) {
        let preview: String = key.chars().take(40).collect();
        return Err(Invalid(format!(
            "unknown setting '{preview}' (known: {})",
            known_keys().join(", ")
        )));
    }
    match key {
        "enabled" | "auto_before_changes" => match text.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(json!(true)),
            "0" | "false" | "no" | "off" => Ok(json!(false)),
            _ => Err(Invalid(format!("{key} takes on / off"))),
        },
        "keep_count" | "max_percent" | "floor_gb" | "rate_minutes" => text
            .trim()
            .parse::<i64>()
            .map(|n| json!(n))
            .map_err(|_| Invalid(format!("{key} takes a whole number"))),
        "extra_excludes" => {
            let items: Vec<String> = text
                .split(':')
                .filter(|p| !p.is_empty())
                .map(ToString::to_string)
                .collect();
            Ok(json!(items))
        }
        "schedule" => Ok(json!(text)),
        _ => Ok(json!(text)),
    }
}

/// Load `/etc/nfua-restore/restore.json` under `root`, filling defaults cleanly.
pub fn load(root: &str) -> RestoreConfig {
    let mut cfg = RestoreConfig::default();
    let path = config_path(root);
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return cfg,
        Err(e) => {
            cfg.error = Some(e.to_string());
            return cfg;
        }
    };
    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            cfg.error = Some(e.to_string());
            return cfg;
        }
    };
    let Some(obj) = parsed.as_object() else {
        cfg.error = Some("not an object".into());
        return cfg;
    };
    let mut subset = Map::new();
    for (k, v) in obj {
        if known_keys().contains(&k.as_str()) {
            subset.insert(k.clone(), v.clone());
        }
    }
    match check(&subset) {
        Ok(checked) => cfg.apply_checked(&checked),
        Err(e) => cfg.error = Some(e.0),
    }
    cfg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_and_check_config() {
        let mut m = Map::new();
        m.insert("enabled".into(), parse_value("enabled", "on").unwrap());
        m.insert("keep_count".into(), parse_value("keep_count", "12").unwrap());
        m.insert("schedule".into(), parse_value("schedule", "weekly").unwrap());
        let checked = check(&m).unwrap();
        assert_eq!(checked["enabled"], json!(true));
        assert_eq!(checked["keep_count"], json!(12));
        assert_eq!(checked["schedule"], json!("weekly"));

        for p in ["/etc", "/etc/sudoers.d", "/etc/polkit-1", "/etc/systemd/system", "/boot/grub"] {
            let mut bad = Map::new();
            bad.insert("extra_excludes".into(), json!([p]));
            assert!(check(&bad).is_err(), "{p} must be blocked");
        }

        let mut bad_pct = Map::new();
        bad_pct.insert("max_percent".into(), json!(95));
        assert!(check(&bad_pct).is_err());
    }
}
