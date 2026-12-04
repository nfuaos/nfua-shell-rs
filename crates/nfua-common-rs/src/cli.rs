//! Reusable CLI hook parser & wire server mirroring `nfua_common.cli`.
//!
//! Supports:
//! - `--status` (JSON, read-only, works whether running or stopped)
//! - `--get KEY`
//! - `--set KEY VALUE` / `--set KEY=VALUE` / `--set K1=V1 K2=V2 ...` (atomic all-or-nothing)
//! - `--keys` (markdown table) & `--keys --json` (machine-readable schema)
//! - `--do ACTION [ARG]`
//! - Server-side `serve_hook()` answering `STATUS`, `GET`, `SET`, `SETMANY`, `DO`

use crate::config;
use crate::ipc::{self, AskResult};
use serde_json::{json, Map, Value};
use std::io::Write;
use std::path::Path;
use std::time::Duration;

/// Exit codes shared across every NFUA OS app.
pub const OK: i32 = 0;
pub const REFUSED: i32 = 1;
pub const USAGE: i32 = 2;

/// Hook flags recognized by `run_hooks`.
pub const HOOKS: &[&str] = &["--status", "--get", "--set", "--do", "--keys"];

/// Specification for a single setting or action key.
#[derive(Debug, Clone)]
pub enum KeySpec {
    Bool {
        default: bool,
        help: String,
    },
    Int {
        default: i64,
        min: i64,
        max: i64,
        also: Vec<i64>,
        clamp: bool,
        help: String,
    },
    Num {
        default: f64,
        min: f64,
        max: f64,
        help: String,
    },
    Word {
        default: String,
        choices: Vec<String>,
        help: String,
    },
    Text {
        default: String,
        max_len: usize,
        allow_empty: bool,
        help: String,
    },
    Names {
        default: Vec<String>,
        most: usize,
        max_len: usize,
        help: String,
    },
    ReadOnly {
        default: Value,
        why: String,
        help: String,
    },
    Action {
        help: String,
    },
}

impl KeySpec {
    pub fn bool(default: bool, help: impl Into<String>) -> Self {
        Self::Bool {
            default,
            help: help.into(),
        }
    }

    pub fn int(default: i64, min: i64, max: i64, help: impl Into<String>) -> Self {
        Self::Int {
            default,
            min,
            max,
            also: Vec::new(),
            clamp: false,
            help: help.into(),
        }
    }

    pub fn word(default: impl Into<String>, choices: &[&str], help: impl Into<String>) -> Self {
        Self::Word {
            default: default.into(),
            choices: choices.iter().map(|s| (*s).to_string()).collect(),
            help: help.into(),
        }
    }

    pub fn text(
        default: impl Into<String>,
        max_len: usize,
        allow_empty: bool,
        help: impl Into<String>,
    ) -> Self {
        Self::Text {
            default: default.into(),
            max_len,
            allow_empty,
            help: help.into(),
        }
    }

    pub fn is_action(&self) -> bool {
        matches!(self, Self::Action { .. })
    }

    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Bool { .. } => "bool",
            Self::Int { .. } => "int",
            Self::Num { .. } => "num",
            Self::Word { .. } => "word",
            Self::Text { .. } => "text",
            Self::Names { .. } => "names",
            Self::ReadOnly { .. } => "readonly",
            Self::Action { .. } => "action",
        }
    }

    pub fn help_text(&self) -> &str {
        match self {
            Self::Bool { help, .. }
            | Self::Int { help, .. }
            | Self::Num { help, .. }
            | Self::Word { help, .. }
            | Self::Text { help, .. }
            | Self::Names { help, .. }
            | Self::ReadOnly { help, .. }
            | Self::Action { help } => help,
        }
    }

    pub fn default_value(&self) -> Value {
        match self {
            Self::Bool { default, .. } => json!(default),
            Self::Int { default, .. } => json!(default),
            Self::Num { default, .. } => json!(default),
            Self::Word { default, .. } => json!(default),
            Self::Text { default, .. } => json!(default),
            Self::Names { default, .. } => json!(default),
            Self::ReadOnly { default, .. } => default.clone(),
            Self::Action { .. } => Value::Null,
        }
    }

    pub fn takes(&self) -> String {
        match self {
            Self::Bool { .. } => "on/off".into(),
            Self::Int { min, max, also, .. } => {
                let prefix: String = also.iter().map(|a| format!("{a} or ")).collect();
                format!("{prefix}{min}..{max}")
            }
            Self::Num { min, max, .. } => format!("{min}..{max}"),
            Self::Word { choices, .. } => choices.join(", "),
            Self::Text { .. } => "text".into(),
            Self::Names { .. } => "a list: a,b,c or a JSON array".into(),
            Self::ReadOnly { .. } => "read-only".into(),
            Self::Action { .. } => "action".into(),
        }
    }

    /// Validate and parse either a JSON value or a CLI string.
    pub fn parse_value(&self, raw: &Value) -> Result<Value, String> {
        match self {
            Self::Bool { .. } => {
                if let Some(b) = raw.as_bool() {
                    return Ok(Value::Bool(b));
                }
                let s = value_as_word(raw);
                match s.as_str() {
                    "1" | "true" | "on" | "yes" => Ok(Value::Bool(true)),
                    "0" | "false" | "off" | "no" => Ok(Value::Bool(false)),
                    _ => Err("needs on/off".into()),
                }
            }
            Self::Int {
                min, max, also, ..
            } => {
                if raw.is_boolean() {
                    return Err("needs a whole number".into());
                }
                let n = if let Some(i) = raw.as_i64() {
                    i
                } else if let Some(s) = raw.as_str() {
                    s.trim()
                        .parse::<i64>()
                        .map_err(|_| format!("needs a whole number {}", self.takes()))?
                } else {
                    return Err(format!("needs a whole number {}", self.takes()));
                };
                if (n >= *min && n <= *max) || also.contains(&n) {
                    Ok(json!(n))
                } else {
                    Err(format!("must be {}", self.takes()))
                }
            }
            Self::Num { min, max, .. } => {
                if raw.is_boolean() {
                    return Err("needs a number".into());
                }
                let n = if let Some(f) = raw.as_f64() {
                    f
                } else if let Some(s) = raw.as_str() {
                    s.trim()
                        .parse::<f64>()
                        .map_err(|_| format!("needs a number {}", self.takes()))?
                } else {
                    return Err(format!("needs a number {}", self.takes()));
                };
                if !n.is_finite() || n < *min || n > *max {
                    return Err(format!("must be {}", self.takes()));
                }
                Ok(json!(n))
            }
            Self::Word { choices, .. } => {
                let Some(s) = raw.as_str() else {
                    return Err(format!("must be one of: {}", self.takes()));
                };
                let lower = s.trim().to_ascii_lowercase();
                for c in choices {
                    if c.to_ascii_lowercase() == lower {
                        return Ok(json!(c));
                    }
                }
                Err(format!("must be one of: {}", self.takes()))
            }
            Self::Text {
                max_len,
                allow_empty,
                ..
            } => {
                let Some(s) = raw.as_str() else {
                    return Err(format!("needs text of up to {max_len} characters, one line"));
                };
                if s.chars().count() > *max_len
                    || s.chars().any(|c| (c as u32) < 32)
                    || (s.is_empty() && !*allow_empty)
                {
                    return Err(format!("needs text of up to {max_len} characters, one line"));
                }
                Ok(json!(s))
            }
            Self::Names { most, max_len, .. } => {
                let items: Vec<String> = match raw {
                    Value::String(s) => {
                        let t = s.trim();
                        if t.starts_with('[') {
                            serde_json::from_str::<Vec<String>>(t)
                                .map_err(|_| "bad JSON list".to_string())?
                        } else {
                            t.split(',').map(|p| p.trim().to_string()).collect()
                        }
                    }
                    Value::Array(arr) => {
                        let mut v = Vec::with_capacity(arr.len());
                        for el in arr {
                            let Some(s) = el.as_str() else {
                                return Err("needs a list of names".into());
                            };
                            v.push(s.trim().to_string());
                        }
                        v
                    }
                    _ => return Err("needs a list of names".into()),
                };
                let mut dedup = Vec::new();
                for item in items {
                    if item.is_empty() {
                        continue;
                    }
                    if item.chars().count() > *max_len || item.chars().any(|c| (c as u32) < 32) {
                        return Err(format!(
                            "at most {most} names of up to {max_len} characters"
                        ));
                    }
                    if !dedup.contains(&item) {
                        dedup.push(item);
                    }
                }
                if dedup.len() > *most {
                    return Err(format!(
                        "at most {most} names of up to {max_len} characters"
                    ));
                }
                Ok(json!(dedup))
            }
            Self::ReadOnly { why, .. } => {
                let msg = if why.is_empty() { "is read-only" } else { why };
                Err(msg.to_string())
            }
            Self::Action { .. } => Err("is an action: use --do".into()),
        }
    }

    /// Return the effective value for a stored JSON value (valid -> parsed, invalid -> default/clamped).
    pub fn effective(&self, stored: Option<&Value>) -> Value {
        let Some(v) = stored else {
            return self.default_value();
        };
        if let Self::ReadOnly { .. } = self {
            return v.clone();
        }
        match self.parse_value(v) {
            Ok(ok) => ok,
            Err(_) => {
                if let Self::Int {
                    min,
                    max,
                    clamp: true,
                    ..
                } = self
                {
                    if let Some(n) = v
                        .as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                    {
                        return json!(n.clamp(*min, *max));
                    }
                }
                self.default_value()
            }
        }
    }

    /// JSON schema description for `--keys --json`.
    pub fn describe(&self) -> Value {
        let mut d = Map::new();
        d.insert("kind".into(), json!(self.kind_name()));
        d.insert("default".into(), self.default_value());
        d.insert("help".into(), json!(self.help_text()));
        d.insert("takes".into(), json!(self.takes()));
        match self {
            Self::Int { min, max, also, .. } => {
                d.insert("min".into(), json!(min));
                d.insert("max".into(), json!(max));
                if !also.is_empty() {
                    d.insert("also".into(), json!(also));
                }
            }
            Self::Num { min, max, .. } => {
                d.insert("min".into(), json!(min));
                d.insert("max".into(), json!(max));
            }
            Self::Word { choices, .. } => {
                d.insert("choices".into(), json!(choices));
            }
            Self::Text {
                max_len,
                allow_empty,
                ..
            } => {
                d.insert("max_length".into(), json!(max_len));
                d.insert("empty".into(), json!(allow_empty));
            }
            Self::Names { most, max_len, .. } => {
                d.insert("most".into(), json!(most));
                d.insert("max_length".into(), json!(max_len));
            }
            Self::ReadOnly { .. } => {
                d.insert("read_only".into(), json!(true));
            }
            Self::Action { .. } => {
                d.insert("action".into(), json!(true));
            }
            Self::Bool { .. } => {}
        }
        Value::Object(d)
    }
}

fn value_as_word(raw: &Value) -> String {
    match raw {
        Value::String(s) => s.trim().to_ascii_lowercase(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

/// Ordered key specification table matching `nfua_common.cli`'s `KEYS` dict.
#[derive(Debug, Clone, Default)]
pub struct KeyTable {
    entries: Vec<(String, KeySpec)>,
}

impl KeyTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, name: impl Into<String>, spec: KeySpec) -> &mut Self {
        let name = name.into();
        if let Some((_, existing)) = self.entries.iter_mut().find(|(k, _)| k == &name) {
            *existing = spec;
        } else {
            self.entries.push((name, spec));
        }
        self
    }

    pub fn get(&self, name: &str) -> Option<&KeySpec> {
        self.entries
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, s)| s)
    }

    pub fn names(&self) -> Vec<&str> {
        self.entries.iter().map(|(k, _)| k.as_str()).collect()
    }

    pub fn setting_names(&self) -> Vec<&str> {
        self.entries
            .iter()
            .filter(|(_, s)| !s.is_action())
            .map(|(k, _)| k.as_str())
            .collect()
    }

    pub fn action_names(&self) -> Vec<&str> {
        self.entries
            .iter()
            .filter(|(_, s)| s.is_action())
            .map(|(k, _)| k.as_str())
            .collect()
    }

    pub fn parse(&self, key: &str, raw: &Value) -> Result<Value, String> {
        let Some(spec) = self.get(key) else {
            return Err(format!(
                "unknown key {key:?} (known: {})",
                self.names().join(", ")
            ));
        };
        spec.parse_value(raw).map_err(|e| format!("{key}: {e}"))
    }

    pub fn parse_many(&self, pairs: &Map<String, Value>) -> Result<Map<String, Value>, String> {
        let mut out = Map::new();
        let mut errors = Vec::new();
        for (k, v) in pairs {
            match self.parse(k, v) {
                Ok(parsed) => {
                    out.insert(k.clone(), parsed);
                }
                Err(e) => errors.push(e),
            }
        }
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        Ok(out)
    }

    /// Compute effective settings map from raw config JSON.
    pub fn effective(&self, data: &Map<String, Value>) -> Map<String, Value> {
        let mut out = Map::new();
        for (k, spec) in &self.entries {
            if spec.is_action() {
                continue;
            }
            let stored = config::get_in(data, k);
            out.insert(k.clone(), spec.effective(stored));
        }
        out
    }

    /// Markdown table representation for `--keys`.
    pub fn markdown_table(&self) -> String {
        let mut rows = vec![
            "| key | values | default | what it does |".to_string(),
            "|---|---|---|---|".to_string(),
        ];
        for (k, spec) in &self.entries {
            let def = serde_json::to_string(&spec.default_value()).unwrap_or_else(|_| "null".into());
            rows.push(format!(
                "| `{k}` | {} | `{def}` | {} |",
                spec.takes(),
                spec.help_text()
            ));
        }
        rows.join("\n")
    }

    /// JSON schema object for `--keys --json`.
    pub fn keys_json(&self) -> Value {
        let mut m = Map::new();
        for (k, spec) in &self.entries {
            m.insert(k.clone(), spec.describe());
        }
        Value::Object(m)
    }
}

/// Answer a hook command line inside a running daemon, or return `None` if `line`
/// is not a hook verb.
pub fn serve_hook<FSettings, FApply, FState>(
    line: &str,
    keys: &KeyTable,
    mut settings_fn: FSettings,
    mut apply_fn: FApply,
    mut state_fn: FState,
) -> Option<String>
where
    FSettings: FnMut() -> Map<String, Value>,
    FApply: FnMut(&str, Value) -> Result<(), String>,
    FState: FnMut() -> Map<String, Value>,
{
    let (verb, rest) = match line.split_once(' ') {
        Some((v, r)) => (v, r),
        None => (line, ""),
    };

    match verb {
        "STATUS" if rest.is_empty() => {
            let mut st = Map::new();
            st.insert("running".into(), json!(true));
            st.insert("pid".into(), json!(std::process::id()));
            for (k, v) in state_fn() {
                st.insert(k, v);
            }
            let eff = keys.effective(&settings_fn());
            st.insert("settings".into(), Value::Object(eff));
            let acts = keys.action_names();
            if !acts.is_empty() {
                st.insert("actions".into(), json!(acts));
            }
            Some(serde_json::to_string(&Value::Object(st)).unwrap_or_else(|_| "{}".into()))
        }
        "GET" => {
            let key = rest.trim();
            match keys.get(key) {
                Some(spec) if !spec.is_action() => {
                    let eff = keys.effective(&settings_fn());
                    let val = eff.get(key).cloned().unwrap_or(Value::Null);
                    Some(format!(
                        "OK {}",
                        serde_json::to_string(&val).unwrap_or_else(|_| "null".into())
                    ))
                }
                _ => Some(format!(
                    "ERR unknown key {key:?} (known: {})",
                    keys.names().join(", ")
                )),
            }
        }
        "SET" => {
            let Some((key, json_text)) = rest.split_once(' ') else {
                return Some("ERR usage: SET key <json>".into());
            };
            let Ok(raw) = serde_json::from_str::<Value>(json_text) else {
                return Some("ERR usage: SET key <json>".into());
            };
            let parsed = match keys.parse(key, &raw) {
                Ok(v) => v,
                Err(e) => return Some(format!("ERR {}", e.replace('\n', " "))),
            };
            if let Err(e) = apply_fn(key, parsed.clone()) {
                return Some(format!("ERR {}", e.replace('\n', " ")));
            }
            let eff = keys.effective(&settings_fn());
            let now = eff.get(key).cloned().unwrap_or(parsed);
            Some(format!(
                "OK {}",
                serde_json::to_string(&now).unwrap_or_else(|_| "null".into())
            ))
        }
        "SETMANY" => {
            let Ok(Value::Object(raw_map)) = serde_json::from_str::<Value>(rest) else {
                return Some("ERR usage: SETMANY <json object>".into());
            };
            if raw_map.is_empty() {
                return Some("ERR usage: SETMANY <json object>".into());
            }
            let values = match keys.parse_many(&raw_map) {
                Ok(v) => v,
                Err(e) => return Some(format!("ERR {}", e.replace('\n', " "))),
            };
            for (k, v) in &values {
                if let Err(e) = apply_fn(k, v.clone()) {
                    return Some(format!("ERR {}", e.replace('\n', " ")));
                }
            }
            let eff = keys.effective(&settings_fn());
            let mut out = Map::new();
            for (k, v) in values {
                out.insert(k.clone(), eff.get(&k).cloned().unwrap_or(v));
            }
            Some(format!(
                "OK {}",
                serde_json::to_string(&Value::Object(out)).unwrap_or_else(|_| "{}".into())
            ))
        }
        _ => None,
    }
}

/// Build the `--status` JSON object (queries running daemon over `sock`, else reads `cfg`).
pub fn query_status<FStopped, FRunning>(
    keys: &KeyTable,
    sock: Option<&Path>,
    cfg: &Path,
    stopped_fn: FStopped,
    running_fn: FRunning,
) -> Map<String, Value>
where
    FStopped: FnOnce() -> Map<String, Value>,
    FRunning: FnOnce() -> Option<u32>,
{
    let sock_res = sock.map(|s| ipc::ask(s, "STATUS", Duration::from_millis(800)));
    if let Some(AskResult::Reply(r)) = &sock_res {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(r) {
            return obj;
        }
    }

    let mut st = Map::new();
    match running_fn() {
        Some(pid) => {
            st.insert("running".into(), json!(true));
            st.insert("pid".into(), json!(pid));
            if matches!(sock_res, Some(AskResult::NoReply)) {
                st.insert("answering".into(), json!(false));
                st.insert("note".into(), json!("running but did not answer"));
            }
        }
        None => {
            st.insert("running".into(), json!(false));
            st.insert("pid".into(), json!(0));
            if matches!(sock_res, Some(AskResult::NoReply)) {
                st.insert(
                    "note".into(),
                    json!("an instance holds the socket but did not answer"),
                );
            }
        }
    }
    for (k, v) in stopped_fn() {
        st.insert(k, v);
    }
    st.insert(
        "settings".into(),
        Value::Object(keys.effective(&config::read(cfg))),
    );
    let acts = keys.action_names();
    if !acts.is_empty() {
        st.insert("actions".into(), json!(acts));
    }
    st
}

/// Convenience wrapper over `run_hooks` for daemons using standard `stdout`/`stderr`
/// and offline config fallback when the daemon socket is not running.
pub fn try_offline_hooks(args: &[String], sock: &Path, cfg: &Path, keys: &KeyTable) -> Option<i32> {
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    let app = sock
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("nfua");
    if args.iter().any(|a| a == "--help" || a == "-h") {
        let _ = writeln!(
            out,
            "Usage: {app} [--status | --get KEY | --set KEY VAL | --keys [--json] | --quit | --version | --help]"
        );
        return Some(0);
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        let _ = writeln!(out, "{app} 0.1.0");
        return Some(0);
    }
    run_hooks(
        args,
        app,
        keys,
        Some(sock),
        cfg,
        false,
        Map::new,
        || ipc::lock_pid(app),
        &mut out,
        &mut err,
    )
}

/// Run CLI hooks (`--status`, `--get`, `--set`, `--keys`) if present in `args`.
/// Returns `Some(exit_code)` when handled, `None` when not a hook invocation.
#[allow(clippy::too_many_arguments)]
pub fn run_hooks<FStopped, FRunning, WOut, WErr>(
    args: &[String],
    app: &str,
    keys: &KeyTable,
    sock: Option<&Path>,
    cfg: &Path,
    strict: bool,
    stopped_fn: FStopped,
    running_fn: FRunning,
    out: &mut WOut,
    err: &mut WErr,
) -> Option<i32>
where
    FStopped: FnOnce() -> Map<String, Value>,
    FRunning: FnOnce() -> Option<u32>,
    WOut: Write,
    WErr: Write,
{
    if args.iter().any(|a| a == "--version" || a == "-V") {
        let _ = writeln!(out, "{app} 0.1.0");
        return Some(0);
    }
    let idx = args.iter().position(|a| HOOKS.contains(&a.as_str()))?;
    if strict && idx != 0 {
        return None;
    }
    let op = args[idx].as_str();
    let rest = &args[idx + 1..];

    let mut fail = |code: i32, msg: &str| -> i32 {
        let _ = writeln!(err, "{app}: {msg}");
        code
    };

    match op {
        "--status" => {
            let st = query_status(keys, sock, cfg, stopped_fn, running_fn);
            let _ = writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(&Value::Object(st)).unwrap_or_else(|_| "{}".into())
            );
            Some(OK)
        }
        "--keys" => {
            if rest.is_empty() {
                let _ = writeln!(out, "{}", keys.markdown_table());
                Some(OK)
            } else if rest.len() == 1 && rest[0] == "--json" {
                let _ = writeln!(
                    out,
                    "{}",
                    serde_json::to_string_pretty(&keys.keys_json()).unwrap_or_else(|_| "{}".into())
                );
                Some(OK)
            } else {
                Some(fail(USAGE, &format!("usage: {app} --keys [--json]")))
            }
        }
        "--get" => {
            if keys.setting_names().is_empty() {
                return Some(fail(REFUSED, &format!("{app} has no settings (only --status)")));
            }
            if rest.len() != 1 {
                return Some(fail(USAGE, &format!("usage: {app} --get KEY")));
            }
            let key = rest[0].as_str();
            match keys.get(key) {
                Some(spec) if spec.is_action() => {
                    return Some(fail(REFUSED, &format!("{key} is an action: use --do")));
                }
                None => {
                    return Some(fail(
                        REFUSED,
                        &format!(
                            "unknown key {key:?} (known: {})",
                            keys.setting_names().join(", ")
                        ),
                    ));
                }
                Some(_) => {}
            }
            let st = query_status(keys, sock, cfg, stopped_fn, running_fn);
            let val = st
                .get("settings")
                .and_then(Value::as_object)
                .and_then(|m| m.get(key))
                .cloned()
                .unwrap_or(Value::Null);
            let _ = writeln!(
                out,
                "{}",
                serde_json::to_string(&val).unwrap_or_else(|_| "null".into())
            );
            Some(OK)
        }
        "--set" => {
            if keys.setting_names().is_empty() {
                return Some(fail(REFUSED, &format!("{app} has no settings (only --status)")));
            }
            if rest.len() >= 2 && rest.iter().all(|a| a.contains('=')) {
                let mut pairs = Map::new();
                for arg in rest {
                    let (k, v) = arg.split_once('=').unwrap();
                    if pairs.contains_key(k) {
                        return Some(fail(USAGE, "--set: a key is given twice"));
                    }
                    pairs.insert(k.to_string(), Value::String(v.to_string()));
                }
                let values = match keys.parse_many(&pairs) {
                    Ok(v) => v,
                    Err(e) => return Some(fail(REFUSED, &format!("{e} (nothing was changed)"))),
                };
                let wire = format!(
                    "SETMANY {}",
                    serde_json::to_string(&Value::Object(pairs)).unwrap_or_else(|_| "{}".into())
                );
                let reply = sock.map(|s| ipc::ask(s, &wire, Duration::from_secs(5)));
                match reply {
                    None | Some(AskResult::NoServer) => {
                        if let Err(e) = config::merge_write(cfg, &values, &[], false) {
                            return Some(fail(REFUSED, &format!("cannot write the settings: {e}")));
                        }
                        let _ = writeln!(
                            out,
                            "{}",
                            serde_json::to_string(&Value::Object(values))
                                .unwrap_or_else(|_| "{}".into())
                        );
                        Some(OK)
                    }
                    Some(AskResult::Reply(r)) if r.starts_with("OK") => {
                        let tail = r[2..].trim();
                        if tail.is_empty() {
                            let _ = writeln!(
                                out,
                                "{}",
                                serde_json::to_string(&Value::Object(values))
                                    .unwrap_or_else(|_| "{}".into())
                            );
                        } else {
                            let _ = writeln!(out, "{tail}");
                        }
                        Some(OK)
                    }
                    Some(AskResult::Reply(r)) => {
                        let msg = r.trim().strip_prefix("ERR ").unwrap_or(r.trim());
                        Some(fail(REFUSED, &format!("{msg} (nothing was changed)")))
                    }
                    Some(AskResult::NoReply) => {
                        Some(fail(REFUSED, "the running app did not answer (nothing was changed)"))
                    }
                }
            } else {
                let (key, text) = if rest.len() == 1 && rest[0].contains('=') {
                    let (k, v) = rest[0].split_once('=').unwrap();
                    (k, v)
                } else if rest.len() == 2 && !rest[0].contains('=') {
                    (rest[0].as_str(), rest[1].as_str())
                } else {
                    return Some(fail(
                        USAGE,
                        &format!(
                            "usage: {app} --set KEY VALUE   (or KEY=VALUE, or K1=V1 K2=V2 ... all or nothing)"
                        ),
                    ));
                };
                let parsed = match keys.parse(key, &Value::String(text.to_string())) {
                    Ok(v) => v,
                    Err(e) => return Some(fail(REFUSED, &e)),
                };
                let wire = format!(
                    "SET {key} {}",
                    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into())
                );
                let reply = sock.map(|s| ipc::ask(s, &wire, Duration::from_secs(5)));
                match reply {
                    None | Some(AskResult::NoServer) => {
                        let mut changes = Map::new();
                        changes.insert(key.to_string(), parsed.clone());
                        if let Err(e) = config::merge_write(cfg, &changes, &[], false) {
                            return Some(fail(REFUSED, &format!("cannot write the settings: {e}")));
                        }
                        let _ = writeln!(
                            out,
                            "{}",
                            serde_json::to_string(&parsed).unwrap_or_else(|_| "null".into())
                        );
                        Some(OK)
                    }
                    Some(AskResult::Reply(r)) if r.starts_with("OK") => {
                        let tail = r[2..].trim();
                        if tail.is_empty() {
                            let _ = writeln!(
                                out,
                                "{}",
                                serde_json::to_string(&parsed).unwrap_or_else(|_| "null".into())
                            );
                        } else {
                            let _ = writeln!(out, "{tail}");
                        }
                        Some(OK)
                    }
                    Some(AskResult::Reply(r)) => {
                        let msg = r.trim().strip_prefix("ERR ").unwrap_or(r.trim());
                        Some(fail(REFUSED, msg))
                    }
                    Some(AskResult::NoReply) => Some(fail(REFUSED, "the running app did not answer")),
                }
            }
        }
        "--do" => Some(fail(REFUSED, &format!("{app}: --do not implemented for this target"))),
        _ => None,
    }
}

/// Computer Management embed protocol version announced in the `EMBED` stdout handshake.
pub const EMBED_PROTO: u32 = 1;

/// Optional embed-protocol features a snap-in implements (host sends `@TOOLBAR` / `@TREE` /
/// `@PANE` only for the ones set).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EmbedCaps {
    pub pane: bool,
    pub tree: bool,
    pub toolbar: bool,
}

/// The `EMBED {...}` handshake line (no trailing newline) a snap-in started with
/// `--embed-into` prints so Computer Management upgrades it from plain XEmbed to the full
/// protocol: `{"proto":1,"wid":…,"pid":…,"app":…,"pane":…,"tree":…,"toolbar":…}`.
pub fn embed_hello_line(wid: u32, pid: u32, app: &str, caps: EmbedCaps) -> String {
    let payload = json!({
        "proto": EMBED_PROTO,
        "wid": wid,
        "pid": pid,
        "app": app,
        "pane": caps.pane,
        "tree": caps.tree,
        "toolbar": caps.toolbar,
    });
    format!("EMBED {payload}")
}

/// Write + flush the `EMBED` handshake for this process to `out` (normally stdout).
pub fn write_embed_hello<W: Write>(out: &mut W, wid: u32, app: &str, caps: EmbedCaps) -> std::io::Result<()> {
    writeln!(out, "{}", embed_hello_line(wid, std::process::id(), app, caps))?;
    out.flush()
}

/// Print the `EMBED` handshake on stdout (errors ignored: a closed pipe just means no host).
pub fn announce_embed(wid: u32, app: &str, caps: EmbedCaps) {
    let _ = write_embed_hello(&mut std::io::stdout(), wid, app, caps);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_embed_hello_line_format_and_write() {
        let line = embed_hello_line(0x1c0_0003, 4242, "nfua-devmgr", EmbedCaps::default());
        let (verb, rest) = line.split_once(' ').unwrap();
        assert_eq!(verb, "EMBED");
        let v: Value = serde_json::from_str(rest).unwrap();
        assert_eq!(v["proto"], json!(1));
        assert_eq!(v["wid"], json!(0x1c0_0003));
        assert_eq!(v["pid"], json!(4242));
        assert_eq!(v["app"], json!("nfua-devmgr"));
        assert_eq!((v["pane"].as_bool(), v["tree"].as_bool(), v["toolbar"].as_bool()), (Some(false), Some(false), Some(false)));
        assert!(!line.contains('\n'));

        let mut buf = Vec::new();
        write_embed_hello(&mut buf, 77, "nfua-eventviewer", EmbedCaps { toolbar: true, ..Default::default() }).unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert!(out.starts_with("EMBED {") && out.ends_with("}\n") && out.lines().count() == 1);
        let v: Value = serde_json::from_str(out.trim().strip_prefix("EMBED ").unwrap()).unwrap();
        assert_eq!(v["wid"], json!(77));
        assert_eq!(v["pid"], json!(std::process::id()));
        assert_eq!(v["toolbar"], json!(true));
    }
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn sample_keys() -> KeyTable {
        let mut t = KeyTable::new();
        t.insert("enabled", KeySpec::bool(true, "show panel"));
        t.insert("step", KeySpec::int(2, 1, 20, "volume step"));
        t.insert(
            "position",
            KeySpec::word("top-left", &["top-left", "top-right"], "corner"),
        );
        t
    }

    #[test]
    fn test_key_parsing_and_effective() {
        let t = sample_keys();
        assert_eq!(t.parse("enabled", &json!("off")).unwrap(), json!(false));
        assert_eq!(t.parse("step", &json!("5")).unwrap(), json!(5));
        assert!(t.parse("step", &json!("99")).is_err());
        assert_eq!(t.parse("position", &json!("TOP-RIGHT")).unwrap(), json!("top-right"));
        assert!(t.parse("unknown", &json!("1")).is_err());

        let mut stored = Map::new();
        stored.insert("step".into(), json!(999)); // out of range -> default 2
        stored.insert("enabled".into(), json!(false));
        let eff = t.effective(&stored);
        assert_eq!(eff.get("step"), Some(&json!(2)));
        assert_eq!(eff.get("enabled"), Some(&json!(false)));
        assert_eq!(eff.get("position"), Some(&json!("top-left")));
    }

    #[test]
    fn test_offline_hooks_status_get_set_keys() {
        let dir = std::env::temp_dir().join(format!(
            "nfua-rust-lab-cli-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.json");
        let t = sample_keys();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let rc = run_hooks(
            &["--set".into(), "step=5".into(), "enabled=off".into()],
            "test-app",
            &t,
            None,
            &cfg,
            true,
            Map::new,
            || None,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, Some(OK));

        out.clear();
        let rc = run_hooks(
            &["--get".into(), "step".into()],
            "test-app",
            &t,
            None,
            &cfg,
            true,
            Map::new,
            || None,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, Some(OK));
        assert_eq!(String::from_utf8(out).unwrap().trim(), "5");

        let mut out = Vec::new();
        let rc = run_hooks(
            &["--keys".into(), "--json".into()],
            "test-app",
            &t,
            None,
            &cfg,
            true,
            Map::new,
            || None,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, Some(OK));
        let schema: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(schema["step"]["min"], json!(1));
        assert_eq!(schema["step"]["max"], json!(20));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_serve_hook_protocol() {
        let t = sample_keys();
        let data = std::cell::RefCell::new(Map::new());
        let reply = serve_hook(
            "SET step \"7\"",
            &t,
            || data.borrow().clone(),
            |k, v| {
                data.borrow_mut().insert(k.to_string(), v);
                Ok(())
            },
            Map::new,
        )
        .unwrap();
        assert_eq!(reply, "OK 7");

        let st_reply = serve_hook(
            "STATUS",
            &t,
            || data.borrow().clone(),
            |_, _| Ok(()),
            || {
                let mut m = Map::new();
                m.insert("visible".into(), json!(false));
                m
            },
        )
        .unwrap();
        let v: Value = serde_json::from_str(&st_reply).unwrap();
        assert_eq!(v["running"], json!(true));
        assert_eq!(v["visible"], json!(false));
        assert_eq!(v["settings"]["step"], json!(7));
    }
}
