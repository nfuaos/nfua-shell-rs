//! Settings schema, atomic JSON persistence (`~/.config/nfua/voice/settings.json`),
//! spoken-name aliases (`~/.config/nfua/voice/aliases.conf`), and `--keys`/`--status`/`--get`/`--set`/`--do`
//! hooks mirroring `nfua-voice/settings.py`.

use crate::{hotkeys, wire};
use nfua_common_rs::config;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;

pub const LANGS: &[&str] = &[
    "layout", "auto", "en", "uk", "de", "pl", "fr", "es", "it", "cs", "pt", "nl",
];
pub const MODELS: &[&str] = &["large-v3-turbo", "large-v3", "medium", "small", "base"];
pub const DEVICES: &[&str] = &["auto", "cuda", "cpu"];
pub const ENGINES: &[&str] = &["auto", "own"];

/// Ordered list of all 14 setting/action keys (exact match with `settings.KEYS`).
pub const KEY_ORDER: &[&str] = &[
    "model",
    "device",
    "cpu_model",
    "engine",
    "language",
    "idle_s",
    "end_silence_s",
    "no_speech_s",
    "max_s",
    "confirm_s",
    "beam_size",
    "keys",
    "add_alias",
    "remove_alias",
];

pub fn settings_file() -> PathBuf {
    wire::config_dir().join("settings.json")
}

pub fn aliases_file() -> PathBuf {
    wire::config_dir().join("aliases.conf")
}

pub fn default_value(key: &str) -> Option<Value> {
    Some(match key {
        "model" => json!("large-v3-turbo"),
        "device" => json!("auto"),
        "cpu_model" => json!("small"),
        "engine" => json!("auto"),
        "language" => json!("layout"),
        "idle_s" => json!(0),
        "end_silence_s" => json!(0.8),
        "no_speech_s" => json!(5.0),
        "max_s" => json!(12.0),
        "confirm_s" => json!(8.0),
        "beam_size" => json!(5),
        "keys" => json!("<Super>c,Menu"),
        _ => return None,
    })
}

pub fn is_action(key: &str) -> bool {
    matches!(key, "add_alias" | "remove_alias")
}

pub fn validate_and_parse(key: &str, raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    match key {
        "model" | "cpu_model" => {
            if MODELS.contains(&trimmed) {
                Ok(json!(trimmed))
            } else {
                Err(format!(
                    "{key} wants one of: {}",
                    MODELS.join(", ")
                ))
            }
        }
        "device" => {
            if DEVICES.contains(&trimmed) {
                Ok(json!(trimmed))
            } else {
                Err(format!("device wants one of: {}", DEVICES.join(", ")))
            }
        }
        "engine" => {
            if ENGINES.contains(&trimmed) {
                Ok(json!(trimmed))
            } else {
                Err(format!("engine wants one of: {}", ENGINES.join(", ")))
            }
        }
        "language" => {
            if LANGS.contains(&trimmed) {
                Ok(json!(trimmed))
            } else {
                Err(format!("language wants one of: {}", LANGS.join(", ")))
            }
        }
        "idle_s" => {
            let v: i64 = trimmed
                .parse()
                .map_err(|_| format!("idle_s wants an integer (-1..3600), got {raw:?}"))?;
            if !(-1..=3600).contains(&v) {
                return Err(format!("idle_s must be between -1 and 3600, got {v}"));
            }
            Ok(json!(v))
        }
        "beam_size" => {
            let v: i64 = trimmed
                .parse()
                .map_err(|_| format!("beam_size wants an integer (1..10), got {raw:?}"))?;
            if !(1..=10).contains(&v) {
                return Err(format!("beam_size must be between 1 and 10, got {v}"));
            }
            Ok(json!(v))
        }
        "end_silence_s" => parse_num(key, trimmed, 0.3, 3.0),
        "no_speech_s" => parse_num(key, trimmed, 1.0, 30.0),
        "max_s" => parse_num(key, trimmed, 3.0, 60.0),
        "confirm_s" => parse_num(key, trimmed, 2.0, 30.0),
        "keys" => {
            let parsed = hotkeys::parse(trimmed)?;
            Ok(json!(parsed.join(",")))
        }
        _ => Err(format!("unknown key {key:?}")),
    }
}

fn parse_num(key: &str, raw: &str, min: f64, max: f64) -> Result<Value, String> {
    let v: f64 = raw
        .parse()
        .map_err(|_| format!("{key} wants a number ({min}..{max}), got {raw:?}"))?;
    if !v.is_finite() || v < min || v > max {
        return Err(format!("{key} must be between {min} and {max}, got {v}"));
    }
    Ok(json!(v))
}

fn value_as_raw(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Effective setting value: `$NFUA_VOICE_<KEY>`, else `settings.json`, else default.
pub fn value(key: &str) -> Value {
    let def = default_value(key).unwrap_or(Value::Null);
    if let Some(env_v) = wire::env_var(&key.to_ascii_uppercase()) {
        if let Ok(parsed) = validate_and_parse(key, &env_v) {
            return parsed;
        }
    }
    let map = config::read(&settings_file());
    if let Some(stored) = map.get(key) {
        if let Ok(parsed) = validate_and_parse(key, &value_as_raw(stored)) {
            return parsed;
        }
    }
    def
}

/// All current settings (file + defaults, without env overrides for `--status` parity).
pub fn all_settings() -> Map<String, Value> {
    let map = config::read(&settings_file());
    let mut out = Map::new();
    for &k in KEY_ORDER {
        if is_action(k) {
            continue;
        }
        let def = default_value(k).unwrap_or(Value::Null);
        let v = map
            .get(k)
            .and_then(|s| validate_and_parse(k, &value_as_raw(s)).ok())
            .unwrap_or(def);
        out.insert(k.to_string(), v);
    }
    out
}

pub fn write_many(changes: &Map<String, Value>) -> Result<(), String> {
    config::merge_write(&settings_file(), changes, &[], true).map(|_| ())
}

/// Exact `--keys` markdown table matching `nfua_common.cli.markdown_table`.
pub fn keys_markdown() -> String {
    let rows: &[(&str, &str, &str, &str)] = &[
        (
            "model",
            "large-v3-turbo / large-v3 / medium / small / base",
            "large-v3-turbo",
            "the Whisper model (bigger = better, more GPU memory)",
        ),
        (
            "device",
            "auto / cuda / cpu",
            "auto",
            "where Whisper runs: auto = the GPU when it works, else the CPU",
        ),
        (
            "cpu_model",
            "large-v3-turbo / large-v3 / medium / small / base",
            "small",
            "the model on the CPU (a PC without a usable GPU; smaller = faster there)",
        ),
        (
            "engine",
            "auto / own",
            "auto",
            "auto = use Dictation's model when it is loaded (no second model in GPU memory); own = always ours",
        ),
        (
            "language",
            "layout / auto / en / uk / de / pl / fr / es / it / cs / pt / nl",
            "layout",
            "layout = the keyboard layout active at the key press; auto = detect",
        ),
        (
            "idle_s",
            "-1..3600",
            "0",
            "seconds the model stays loaded after a command (0 = unload at once, -1 = always)",
        ),
        (
            "end_silence_s",
            "0.3..3.0",
            "0.8",
            "this much silence after speech ends listening",
        ),
        (
            "no_speech_s",
            "1..30",
            "5",
            "listening ends after this long without speech",
        ),
        (
            "max_s",
            "3..60",
            "12",
            "listening ends after this long anyway",
        ),
        (
            "confirm_s",
            "2..30",
            "8",
            "how long a 'Did you mean' offer waits for the second press",
        ),
        (
            "beam_size",
            "1..10",
            "5",
            "Whisper's beam size (more = a little better, slower)",
        ),
        (
            "keys",
            "key combinations, e.g. <Super>c,Menu",
            "<Super>c,Menu",
            "shortcuts that start listening: each free one is bound at once, one that runs something else is left alone (Key Binder shows and rebinds them)",
        ),
        (
            "add_alias",
            "action (NAME=TARGET)",
            "—",
            "add or replace a spoken name: NAME=TARGET (a desktop id, url:..., folder:...)",
        ),
        (
            "remove_alias",
            "action (NAME)",
            "—",
            "remove a spoken name",
        ),
    ];
    let mut lines = vec![
        "| key | values | default | what it does |".to_string(),
        "|---|---|---|---|".to_string(),
    ];
    for &(k, vals, def, help) in rows {
        lines.push(format!("| `{k}` | {vals} | `{def}` | {help} |"));
    }
    lines.join("\n")
}

/// Exact `--keys --json` schema matching `nfua_common.cli` (preserves key insertion order).
pub fn keys_json() -> Value {
    let mut m = Map::new();
    m.insert(
        "model".into(),
        json!({
            "kind": "word",
            "choices": MODELS,
            "default": "large-v3-turbo",
            "help": "the Whisper model (bigger = better, more GPU memory)",
        }),
    );
    m.insert(
        "device".into(),
        json!({
            "kind": "word",
            "choices": DEVICES,
            "default": "auto",
            "help": "where Whisper runs: auto = the GPU when it works, else the CPU",
        }),
    );
    m.insert(
        "cpu_model".into(),
        json!({
            "kind": "word",
            "choices": MODELS,
            "default": "small",
            "help": "the model on the CPU (a PC without a usable GPU; smaller = faster there)",
        }),
    );
    m.insert(
        "engine".into(),
        json!({
            "kind": "word",
            "choices": ENGINES,
            "default": "auto",
            "help": "auto = use Dictation's model when it is loaded (no second model in GPU memory); own = always ours",
        }),
    );
    m.insert(
        "language".into(),
        json!({
            "kind": "word",
            "choices": LANGS,
            "default": "layout",
            "help": "layout = the keyboard layout active at the key press; auto = detect",
        }),
    );
    m.insert(
        "idle_s".into(),
        json!({
            "kind": "int",
            "min": -1,
            "max": 3600,
            "default": 0,
            "help": "seconds the model stays loaded after a command (0 = unload at once, -1 = always)",
        }),
    );
    m.insert(
        "end_silence_s".into(),
        json!({
            "kind": "num",
            "min": 0.3,
            "max": 3.0,
            "default": 0.8,
            "help": "this much silence after speech ends listening",
        }),
    );
    m.insert(
        "no_speech_s".into(),
        json!({
            "kind": "num",
            "min": 1,
            "max": 30,
            "default": 5,
            "help": "listening ends after this long without speech",
        }),
    );
    m.insert(
        "max_s".into(),
        json!({
            "kind": "num",
            "min": 3,
            "max": 60,
            "default": 12,
            "help": "listening ends after this long anyway",
        }),
    );
    m.insert(
        "confirm_s".into(),
        json!({
            "kind": "num",
            "min": 2,
            "max": 30,
            "default": 8,
            "help": "how long a 'Did you mean' offer waits for the second press",
        }),
    );
    m.insert(
        "beam_size".into(),
        json!({
            "kind": "int",
            "min": 1,
            "max": 10,
            "default": 5,
            "help": "Whisper's beam size (more = a little better, slower)",
        }),
    );
    m.insert(
        "keys".into(),
        json!({
            "kind": "custom",
            "default": "<Super>c,Menu",
            "takes": "key combinations, e.g. <Super>c,Menu",
            "help": "shortcuts that start listening: each free one is bound at once, one that runs something else is left alone (Key Binder shows and rebinds them)",
        }),
    );
    m.insert(
        "add_alias".into(),
        json!({
            "action": true,
            "takes": "NAME=TARGET",
            "help": "add or replace a spoken name: NAME=TARGET (a desktop id, url:..., folder:...)",
        }),
    );
    m.insert(
        "remove_alias".into(),
        json!({
            "action": true,
            "takes": "NAME",
            "help": "remove a spoken name",
        }),
    );
    Value::Object(m)
}

/// Read `aliases.conf` preserving original written casing in file order.
pub fn aliases() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let Ok(raw) = fs::read_to_string(aliases_file()) else {
        return out;
    };
    for line in raw.lines() {
        let body = line.split('#').next().unwrap_or("").trim();
        if let Some((k, v)) = body.split_once('=') {
            let kt = k.trim();
            let vt = v.trim();
            if !kt.is_empty() && !vt.is_empty() {
                if let Some(pos) = out.iter().position(|(ek, _)| ek == kt) {
                    out[pos].1 = vt.to_string();
                } else {
                    out.push((kt.to_string(), vt.to_string()));
                }
            }
        }
    }
    out
}

pub fn aliases_json() -> Value {
    let mut m = Map::new();
    for (k, v) in aliases() {
        m.insert(k, Value::String(v));
    }
    Value::Object(m)
}

fn same_alias_line(line: &str, name: &str) -> bool {
    let body = line.split('#').next().unwrap_or("");
    let Some((left, _)) = body.split_once('=') else {
        return false;
    };
    let lnorm = left
        .trim()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let nnorm = name
        .trim()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    lnorm == nnorm
}

fn write_aliases_atomic<F: FnOnce(Vec<String>) -> Vec<String>>(change: F) -> Result<(), String> {
    let path = aliases_file();
    let lines = match fs::read_to_string(&path) {
        Ok(s) => s.lines().map(String::from).collect(),
        Err(_) => vec![
            "# Voice Commands: your spoken names (spoken name = desktop id | url:... | folder:...)"
                .to_string(),
        ],
    };
    let next = change(lines);
    if let Some(parent) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension(format!("conf.tmp{}", std::process::id()));
    let mut content = next.join("\n");
    content.push('\n');
    fs::write(&tmp, content).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

pub fn add_alias(arg: &str) -> Result<Value, String> {
    let Some((name_raw, target_raw)) = arg.split_once('=') else {
        return Err("add_alias wants NAME=TARGET".into());
    };
    let name = name_raw.trim();
    let target = target_raw.trim();
    if name.is_empty() || target.is_empty() || arg.contains('\n') || arg.contains('#') {
        return Err("add_alias wants NAME=TARGET (one line, no #)".into());
    }
    let name_s = name.to_string();
    let target_s = target.to_string();
    write_aliases_atomic(|lines| {
        let mut out: Vec<String> = lines
            .into_iter()
            .filter(|ln| !same_alias_line(ln, &name_s))
            .collect();
        out.push(format!("{name_s} = {target_s}"));
        out
    })?;
    Ok(json!({ "added": name, "target": target }))
}

pub fn remove_alias(arg: &str) -> Result<Value, String> {
    let name = arg.trim();
    if name.is_empty() {
        return Err("remove_alias wants the NAME".into());
    }
    let exists = aliases()
        .iter()
        .any(|(k, _)| k.to_lowercase() == name.to_lowercase());
    if !exists {
        return Err(format!("no spoken name {name:?}"));
    }
    let name_s = name.to_string();
    write_aliases_atomic(|lines| {
        lines
            .into_iter()
            .filter(|ln| !same_alias_line(ln, &name_s))
            .collect()
    })?;
    Ok(json!({ "removed": name }))
}

pub fn do_action(name: &str, arg: &str) -> Result<Value, String> {
    if !wire::may_write() {
        return Err(format!(
            "an {} or a test harness never changes your spoken names",
            wire::automation_label()
        ));
    }
    match name {
        "add_alias" => add_alias(arg),
        "remove_alias" => remove_alias(arg),
        _ => Err(format!("unknown action {name:?}")),
    }
}

#[allow(dead_code)]
pub fn aliases_map() -> BTreeMap<String, String> {
    aliases().into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_settings_reject_malformed_and_russian() {
        // Zero-Russian rule: Russian is never a selectable speech language.
        assert!(validate_and_parse("language", "ru").is_err());
        assert!(!LANGS.contains(&"ru"));
        // Malformed / hostile numbers never pass (they would panic Duration later).
        for bad in ["NaN", "inf", "-inf", "1e308", "", "  ", "8s", "\u{0}"] {
            assert!(validate_and_parse("confirm_s", bad).is_err(), "{bad:?}");
            assert!(validate_and_parse("max_s", bad).is_err(), "{bad:?}");
        }
        assert!(validate_and_parse("idle_s", "-2").is_err());
        assert!(validate_and_parse("idle_s", "99999999999999999999").is_err());
        assert!(validate_and_parse("beam_size", "0").is_err());
    }

    #[test]
    fn test_settings_validation() {
        assert_eq!(validate_and_parse("language", "uk").unwrap(), json!("uk"));
        assert!(validate_and_parse("language", "klingon").is_err());
        assert_eq!(validate_and_parse("idle_s", "30").unwrap(), json!(30));
        assert!(validate_and_parse("beam_size", "99").is_err());
        assert!(validate_and_parse("bogus", "1").is_err());
        assert_eq!(
            validate_and_parse("keys", "<Super>c, Menu").unwrap(),
            json!("<Super>c,Menu")
        );
    }

    #[test]
    fn test_keys_table_and_json() {
        let md = keys_markdown();
        assert!(md.starts_with("| key | values | default | what it does |"));
        for &k in KEY_ORDER {
            assert!(md.contains(&format!("| `{k}` |")));
        }
        let j = keys_json();
        let obj = j.as_object().unwrap();
        assert_eq!(obj["beam_size"]["min"], json!(1));
        assert_eq!(obj["beam_size"]["max"], json!(10));
        assert_eq!(obj["add_alias"]["action"], json!(true));
    }
}
