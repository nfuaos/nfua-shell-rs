//! CLI argument parser and `--status` / `--get` / `--set` / `--keys` / `--quit` hooks.
//!
//! Matches `nfua-eventviewer/eventviewer.py` + `watchercli.py` contract 1:1 with zero
//! X11 connection overhead for CLI invocations.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::{config, ipc, paths, theme};
use serde_json::{json, Map, Value};

pub const APP_NAME: &str = "eventviewer";
pub const SERVER_APP: &str = "nfua-eventviewer";

#[derive(Debug, Clone, Default)]
pub struct LaunchOpts {
    pub start_log: Option<String>,
    pub levels: Vec<u8>,
    pub since_usec: Option<i64>,
    pub embed_into: Option<u32>,
    pub embed_top: Option<u32>,
    pub standalone: bool,
    pub shot_path: Option<PathBuf>,
    pub theme_override: Option<String>,
}

pub fn watcher_config_path() -> PathBuf {
    if let Ok(over) = env::var("NFUA_EVENTVIEWER_WATCHER_CONFIG") {
        if !over.trim().is_empty() {
            return PathBuf::from(over);
        }
    }
    paths::config_dir(APP_NAME)
        .unwrap_or_else(|_| paths::home_dir().join(".config/nfua/eventviewer"))
        .join("watcher.json")
}

pub fn viewer_config_path() -> PathBuf {
    if let Ok(over) = env::var("NFUA_EVENTVIEWER_CONFIG") {
        if !over.trim().is_empty() {
            return PathBuf::from(over);
        }
    }
    paths::config_dir(APP_NAME)
        .unwrap_or_else(|_| paths::home_dir().join(".config/nfua/eventviewer"))
        .join("config.json")
}

pub fn parse_theme_pref(raw: &str) -> Result<String, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" | "follow" | "system" => Ok("auto".into()),
        "dark" => Ok("dark".into()),
        "light" => Ok("light".into()),
        _ => Err("must be one of: auto, dark, light".into()),
    }
}

pub fn load_viewer_theme_pref() -> String {
    let cfg = config::read(&viewer_config_path());
    cfg.get("theme")
        .and_then(Value::as_str)
        .and_then(|s| parse_theme_pref(s).ok())
        .unwrap_or_else(|| "auto".into())
}

pub fn save_viewer_theme_pref(pref: &str) -> Result<(), String> {
    let norm = parse_theme_pref(pref)?;
    let mut changes = Map::new();
    changes.insert("theme".into(), json!(norm));
    config::merge_write(&viewer_config_path(), &changes, &[], true).map(|_| ())
}

pub fn watcher_data_dir() -> PathBuf {
    if let Ok(over) = env::var("NFUA_EVENTVIEWER_DATA") {
        if !over.trim().is_empty() {
            return PathBuf::from(over);
        }
    }
    paths::app_dir(paths::XdgKind::Data, APP_NAME)
        .unwrap_or_else(|_| paths::home_dir().join(".local/share/nfua/eventviewer"))
}

struct KeyMeta {
    name: &'static str,
    kind: &'static str,
    takes: &'static str,
    help: &'static str,
    read_only: bool,
    why: &'static str,
}

const WATCHER_KEYS: &[KeyMeta] = &[
    KeyMeta {
        name: "enabled",
        kind: "bool",
        takes: "on/off",
        help: "enable the resident Event Viewer tray watcher (opt-in)",
        read_only: false,
        why: "",
    },
    KeyMeta {
        name: "badge_levels",
        kind: "custom",
        takes: "list of critical, error, warning",
        help: "levels counted on the tray badge",
        read_only: false,
        why: "",
    },
    KeyMeta {
        name: "inbox_levels",
        kind: "custom",
        takes: "list of critical, error, warning",
        help: "levels written to the error-handler inbox",
        read_only: false,
        why: "",
    },
    KeyMeta {
        name: "show_icon",
        kind: "word",
        takes: "critical, errors, always",
        help: "when the tray icon is visible",
        read_only: false,
        why: "",
    },
    KeyMeta {
        name: "notify_critical",
        kind: "bool",
        takes: "on/off",
        help: "desktop notification for Critical",
        read_only: false,
        why: "",
    },
    KeyMeta {
        name: "dedup_minutes",
        kind: "num",
        takes: "0..1440",
        help: "same source + event ID within this = one event",
        read_only: false,
        why: "",
    },
    KeyMeta {
        name: "inbox_per_hour",
        kind: "int",
        takes: "0..1000",
        help: "inbox rate limit",
        read_only: false,
        why: "",
    },
    KeyMeta {
        name: "notify_per_hour",
        kind: "int",
        takes: "0..1000",
        help: "notification rate limit",
        read_only: false,
        why: "",
    },
    KeyMeta {
        name: "context_lines",
        kind: "int",
        takes: "0..1000",
        help: "journal lines around the event in an inbox file",
        read_only: false,
        why: "",
    },
    KeyMeta {
        name: "context_delay_seconds",
        kind: "num",
        takes: "0..300",
        help: "wait before collecting those lines",
        read_only: false,
        why: "",
    },
    KeyMeta {
        name: "lookback_hours",
        kind: "num",
        takes: "0..8760",
        help: "catch-up window at start (applies at next start)",
        read_only: false,
        why: "",
    },
    KeyMeta {
        name: "hook",
        kind: "read-only",
        takes: "read-only here",
        help: "command run with the inbox JSON path",
        read_only: true,
        why: "runs a command",
    },
    KeyMeta {
        name: "secret_files",
        kind: "read-only",
        takes: "read-only here",
        help: "files whose contents are always redacted",
        read_only: true,
        why: "removing an entry weakens redaction",
    },
    KeyMeta {
        name: "ignore",
        kind: "custom",
        takes: "JSON list of {source, event_id?, contains?}",
        help: "ignore rules (also from the viewer's right-click)",
        read_only: false,
        why: "",
    },
    KeyMeta {
        name: "ignore_selftest",
        kind: "bool",
        takes: "on/off",
        help: "ignore the test suites' eventviewer-selftest* entries",
        read_only: false,
        why: "",
    },
    KeyMeta {
        name: "ignore_automation_sessions",
        kind: "bool",
        takes: "on/off",
        help: "ignore errors of processes automation sessions run",
        read_only: false,
        why: "",
    },
    KeyMeta {
        name: "theme",
        kind: "word",
        takes: "auto, dark, light",
        help: "viewer theme override (auto follows shell theme)",
        read_only: false,
        why: "",
    },
];

pub fn watcher_defaults() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("enabled".into(), json!(false));
    m.insert("badge_levels".into(), json!(["critical", "error"]));
    m.insert("inbox_levels".into(), json!([]));
    m.insert("show_icon".into(), json!("critical"));
    m.insert("notify_critical".into(), json!(true));
    m.insert("dedup_minutes".into(), json!(10));
    m.insert("inbox_per_hour".into(), json!(12));
    m.insert("notify_per_hour".into(), json!(6));
    m.insert("context_lines".into(), json!(50));
    m.insert("context_delay_seconds".into(), json!(5));
    m.insert("lookback_hours".into(), json!(72));
    m.insert("hook".into(), json!(""));
    m.insert("secret_files".into(), json!([]));
    m.insert("ignore".into(), json!([]));
    m.insert("ignore_selftest".into(), json!(true));
    m.insert("ignore_automation_sessions".into(), json!(true));
    m
}

pub fn load_watcher_settings() -> Map<String, Value> {
    let mut eff = watcher_defaults();
    let cfg = config::read(&watcher_config_path());
    for (k, v) in cfg {
        if eff.contains_key(&k) {
            eff.insert(k, v);
        }
    }
    eff
}

/// Returns true only when `watcher.json` explicitly enables the tray watcher (`"enabled": true`).
/// Fresh installs with missing or empty config default to `false` (opt-in).
pub fn is_watcher_enabled_at(path: &Path) -> bool {
    if !path.exists() {
        return false;
    }
    config::read(path)
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

pub fn is_watcher_enabled() -> bool {
    is_watcher_enabled_at(&watcher_config_path())
}

pub fn add_tray_ignore_rule(source: &str, event_id: Option<u16>) -> Result<Value, String> {
    let mut rule = Map::new();
    rule.insert("source".into(), json!(source));
    if let Some(eid) = event_id {
        rule.insert("event_id".into(), json!(eid));
    }
    let rule_val = Value::Object(rule);
    let current = load_watcher_settings();
    let mut rules: Vec<Value> = current
        .get("ignore")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    rules.retain(|r| r != &rule_val);
    rules.push(rule_val.clone());
    let mut changes = Map::new();
    changes.insert("ignore".into(), Value::Array(rules));
    config::merge_write(&watcher_config_path(), &changes, &[], true)?;
    Ok(rule_val)
}

fn find_watcher_pid() -> Option<u32> {
    let lock = watcher_data_dir().join("watcher.lock");
    let pid_str = fs::read_to_string(&lock).ok()?;
    let pid: u32 = pid_str.trim().parse().ok()?;
    let cmdline = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    if cmdline.windows(10).any(|w| w == b"watcher.py")
        || cmdline.windows(11).any(|w| w == b"evt-watcher")
        || cmdline.windows(13).any(|w| w == b"nfua-evtwatch")
    {
        Some(pid)
    } else {
        None
    }
}

fn parse_bool(raw: &str) -> Result<Value, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Ok(Value::Bool(true)),
        "0" | "false" | "off" | "no" => Ok(Value::Bool(false)),
        _ => Err("needs on/off".into()),
    }
}

fn parse_levels(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    let list: Vec<String> = if trimmed.starts_with('[') {
        let v: Value = serde_json::from_str(trimmed).map_err(|_| "invalid JSON array".to_string())?;
        let arr = v.as_array().ok_or_else(|| "needs a JSON list".to_string())?;
        let mut out = Vec::new();
        for item in arr {
            let s = item
                .as_str()
                .ok_or_else(|| "needs a list of critical, error, warning".to_string())?;
            out.push(s.trim().to_ascii_lowercase());
        }
        out
    } else if trimmed.is_empty() {
        Vec::new()
    } else {
        trimmed
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    };
    for x in &list {
        if !matches!(x.as_str(), "critical" | "error" | "warning") {
            return Err("needs a list of critical, error, warning".into());
        }
    }
    Ok(json!(list))
}

fn parse_num(raw: &str, min: f64, max: f64) -> Result<Value, String> {
    let n: f64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("needs a number {min}..{max}"))?;
    if !n.is_finite() || n < min || n > max {
        return Err(format!("must be {min}..{max}"));
    }
    if (n.fract()).abs() < 1e-9 {
        Ok(json!(n as i64))
    } else {
        Ok(json!(n))
    }
}

fn parse_int(raw: &str, min: i64, max: i64) -> Result<Value, String> {
    let n: i64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("needs a whole number {min}..{max}"))?;
    if n < min || n > max {
        return Err(format!("must be {min}..{max}"));
    }
    Ok(json!(n))
}

fn parse_ignore(raw: &str) -> Result<Value, String> {
    let v: Value = serde_json::from_str(raw.trim())
        .map_err(|_| "needs a JSON list of {source, event_id?, contains?}".to_string())?;
    let arr = v
        .as_array()
        .ok_or_else(|| "needs a JSON list of {source, event_id?, contains?}".to_string())?;
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| "each rule must be an object".to_string())?;
        let src = obj.get("source").and_then(Value::as_str).unwrap_or("");
        if src.is_empty() {
            return Err("each rule requires non-empty \"source\"".into());
        }
        for (k, val) in obj {
            match k.as_str() {
                "source" => {}
                "event_id" => {
                    if val.as_i64().is_none() {
                        return Err("event_id must be an integer".into());
                    }
                }
                "contains" => {
                    if val.as_str().is_none() {
                        return Err("contains must be text".into());
                    }
                }
                _ => return Err(format!("unknown rule field: {k}")),
            }
        }
    }
    Ok(v)
}

fn parse_setting_value(key: &str, raw: &str) -> Result<Value, String> {
    let meta = WATCHER_KEYS
        .iter()
        .find(|m| m.name == key)
        .ok_or_else(|| format!("unknown key: {key}"))?;
    if meta.read_only {
        return Err(format!(
            "not settable from the command line ({}); edit {}",
            meta.why,
            watcher_config_path().display()
        ));
    }
    match key {
        "badge_levels" | "inbox_levels" => parse_levels(raw),
        "show_icon" => {
            let low = raw.trim().to_ascii_lowercase();
            if matches!(low.as_str(), "critical" | "errors" | "always") {
                Ok(json!(low))
            } else {
                Err("must be one of: critical, errors, always".into())
            }
        }
        "enabled" | "notify_critical" | "ignore_selftest" | "ignore_automation_sessions" => {
            parse_bool(raw)
        }
        "dedup_minutes" => parse_num(raw, 0.0, 1440.0),
        "inbox_per_hour" | "notify_per_hour" | "context_lines" => parse_int(raw, 0, 1000),
        "context_delay_seconds" => parse_num(raw, 0.0, 300.0),
        "lookback_hours" => parse_num(raw, 0.0, 24.0 * 365.0),
        "ignore" => parse_ignore(raw),
        "theme" => parse_theme_pref(raw).map(Value::String),
        _ => Err(format!("unknown key: {key}")),
    }
}

pub fn build_status_json() -> Value {
    let cfg_path = watcher_config_path();
    let settings = load_watcher_settings();
    let pid = find_watcher_pid();
    let th = theme::current_theme();
    let viewer_pref = load_viewer_theme_pref();
    let viewer_mode = match viewer_pref.as_str() {
        "light" => "light",
        "dark" => "dark",
        _ => th.apps_mode.as_str(),
    };
    let read_only: Vec<&str> = WATCHER_KEYS
        .iter()
        .filter(|m| m.read_only)
        .map(|m| m.name)
        .collect();
    json!({
        "app": "nfua-eventviewer-watcher",
        "enabled": is_watcher_enabled(),
        "running": pid.is_some(),
        "pid": pid.unwrap_or(0),
        "config": cfg_path.display().to_string(),
        "config_exists": cfg_path.exists(),
        "inbox": {
            "unhandled": 0,
            "by_status": {
                "new": 0,
                "investigating": 0,
                "fix-proposed": 0,
                "fixed": 0,
                "ignored": 0
            }
        },
        "read_only_keys": read_only,
        "theme": th.shell_mode.as_str(),
        "accent": th.accent,
        "has_light": true,
        "viewer_theme": {
            "theme": viewer_mode,
            "preference": viewer_pref,
            "accent": th.accent,
            "has_light": true
        },
        "settings": settings,
    })
}

/// If `args` is a CLI hook (`--status`, `--get`, `--set`, `--keys`, `--quit`), executes it
/// immediately and returns `Some(exit_code)`. Otherwise returns `None` to launch the GUI.
pub fn try_run_cli_hook(args: &[String]) -> Option<i32> {
    let first = args.first()?.as_str();
    match first {
        "--status" => {
            println!(
                "{}",
                serde_json::to_string_pretty(&build_status_json()).unwrap_or_else(|_| "{}".into())
            );
            Some(0)
        }
        "--get" => {
            let Some(key) = args.get(1) else {
                eprintln!("nfua-eventviewer: --get needs a KEY");
                return Some(2);
            };
            if key == "theme" {
                println!(
                    "{}",
                    serde_json::to_string(&Value::String(load_viewer_theme_pref()))
                        .unwrap_or_default()
                );
                return Some(0);
            }
            let settings = load_watcher_settings();
            match settings.get(key) {
                Some(val) => {
                    println!("{}", serde_json::to_string(val).unwrap_or_default());
                    Some(0)
                }
                None => {
                    eprintln!("nfua-eventviewer: unknown key: {key}");
                    Some(1)
                }
            }
        }
        "--set" => {
            if args.len() < 2 {
                eprintln!("nfua-eventviewer: --set needs KEY VALUE or KEY=VALUE");
                return Some(2);
            }
            let mut pairs: Vec<(String, String)> = Vec::new();
            let rest = &args[1..];
            if rest.len() == 2 && !rest[0].contains('=') {
                pairs.push((rest[0].clone(), rest[1].clone()));
            } else {
                for item in rest {
                    if let Some((k, v)) = item.split_once('=') {
                        pairs.push((k.to_string(), v.to_string()));
                    } else {
                        eprintln!("nfua-eventviewer: --set needs KEY VALUE or KEY=VALUE");
                        return Some(2);
                    }
                }
            }
            let mut watcher_parsed = Map::new();
            let mut viewer_parsed = Map::new();
            let mut all_parsed = Map::new();
            for (k, v) in pairs {
                match parse_setting_value(&k, &v) {
                    Ok(val) => {
                        if k == "theme" {
                            viewer_parsed.insert(k.clone(), val.clone());
                        } else {
                            watcher_parsed.insert(k.clone(), val.clone());
                        }
                        all_parsed.insert(k, val);
                    }
                    Err(err) => {
                        eprintln!("nfua-eventviewer: {k}: {err}");
                        return Some(1);
                    }
                }
            }
            if !watcher_parsed.is_empty() {
                if let Err(err) =
                    config::merge_write(&watcher_config_path(), &watcher_parsed, &[], true)
                {
                    eprintln!("nfua-eventviewer: {err}");
                    return Some(1);
                }
            }
            if !viewer_parsed.is_empty() {
                if let Err(err) =
                    config::merge_write(&viewer_config_path(), &viewer_parsed, &[], true)
                {
                    eprintln!("nfua-eventviewer: {err}");
                    return Some(1);
                }
            }
            println!(
                "{}",
                serde_json::to_string(&Value::Object(all_parsed))
                    .unwrap_or_else(|_| "{}".into())
            );
            Some(0)
        }
        "--keys" => {
            let as_json = args.get(1).map(String::as_str) == Some("--json");
            let mut defs = watcher_defaults();
            defs.insert("theme".into(), json!("auto"));
            if as_json {
                let mut map = Map::new();
                for m in WATCHER_KEYS {
                    map.insert(
                        m.name.into(),
                        json!({
                            "kind": m.kind,
                            "default": defs.get(m.name).cloned().unwrap_or(Value::Null),
                            "takes": m.takes,
                            "help": m.help,
                            "read_only": m.read_only,
                        }),
                    );
                }
                println!(
                    "{}",
                    serde_json::to_string_pretty(&Value::Object(map)).unwrap_or_default()
                );
            } else {
                println!("| Key | Values | Default | What it does |");
                println!("|---|---|---|---|");
                for m in WATCHER_KEYS {
                    let def = defs
                        .get(m.name)
                        .map(|v| serde_json::to_string(v).unwrap_or_default())
                        .unwrap_or_default();
                    println!("| `{}` | {} | `{}` | {} |", m.name, m.takes, def, m.help);
                }
            }
            Some(0)
        }
        "--quit" => {
            // Try running viewer Unix socket first, then watcher lock PID
            let sock = ipc::socket_path(SERVER_APP, true);
            if sock.exists() {
                let _ = ipc::ask(&sock, "QUIT", std::time::Duration::from_millis(500));
            }
            if let Some(pid) = find_watcher_pid() {
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGTERM);
                }
            }
            Some(0)
        }
        "--help" | "-h" => {
            println!(
                "Usage: nfua-eventviewer-rs [system|application|security|setup|crashes|nfua_shell|admin|kernel]\n\
                 Options:\n  \
                 --levels 1,2       Filter initial severity levels (1=Critical..4=Information)\n  \
                 --since USEC       Filter events since realtime microseconds\n  \
                 --embed-into XID   Embed inside Computer Management host window\n  \
                 --embed-top XID    Host top-level window XID\n  \
                 --standalone       Force standalone window mode\n  \
                 --theme MODE       Override viewer theme (auto|dark|light)\n  \
                 --status           Print watcher & viewer status JSON\n  \
                 --get KEY          Print setting value as JSON\n  \
                 --set KEY VALUE    Set watcher setting atomically\n  \
                 --keys [--json]    Print supported setting keys\n  \
                 --quit             Stop running instance cleanly"
            );
            Some(0)
        }
        _ => None,
    }
}

fn parse_xid(s: &str) -> Result<u32, String> {
    let t = s.trim();
    let v = if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16)
    } else {
        t.parse::<u32>()
    };
    match v {
        Ok(id) if id != 0 => Ok(id),
        _ => Err(format!("invalid window XID: {s}")),
    }
}

pub fn parse_launch_opts(args: &[String]) -> Result<LaunchOpts, String> {
    let mut opts = LaunchOpts::default();
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--levels" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "--levels requires a value".to_string())?;
                opts.levels = val
                    .split(',')
                    .filter_map(|p| p.trim().parse::<u8>().ok())
                    .filter(|&l| (1..=4).contains(&l))
                    .collect();
                i += 2;
            }
            "--since" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "--since requires microseconds".to_string())?;
                if let Ok(u) = val.trim().parse::<i64>() {
                    opts.since_usec = Some(u);
                }
                i += 2;
            }
            "--embed-into" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "--embed-into requires a window XID".to_string())?;
                opts.embed_into = Some(parse_xid(val)?);
                i += 2;
            }
            "--embed-top" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "--embed-top requires a window XID".to_string())?;
                opts.embed_top = Some(parse_xid(val)?);
                i += 2;
            }
            "--standalone" => {
                opts.standalone = true;
                i += 1;
            }
            "--shot" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "--shot requires a path".to_string())?;
                opts.shot_path = Some(PathBuf::from(val));
                i += 2;
            }
            "--theme" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "--theme requires auto, dark, or light".to_string())?;
                opts.theme_override = Some(parse_theme_pref(val)?);
                i += 2;
            }
            "-session" | "--session" => {
                i += 2;
            }
            other if other.starts_with('-') => {
                i += 1;
            }
            pos => {
                if opts.start_log.is_none() {
                    opts.start_log = Some(pos.to_ascii_lowercase());
                }
                i += 1;
            }
        }
    }
    if opts.standalone {
        opts.embed_into = None;
        opts.embed_top = None;
    }
    Ok(opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_setting_values_and_readonly() {
        assert_eq!(
            parse_setting_value("badge_levels", "critical,warning").unwrap(),
            json!(["critical", "warning"])
        );
        assert!(parse_setting_value("badge_levels", "bogus").is_err());
        assert_eq!(parse_setting_value("enabled", "on").unwrap(), json!(true));
        assert_eq!(parse_setting_value("enabled", "off").unwrap(), json!(false));
        assert!(parse_setting_value("enabled", "maybe").is_err());
        assert_eq!(
            parse_setting_value("notify_critical", "off").unwrap(),
            json!(false)
        );
        assert_eq!(parse_setting_value("dedup_minutes", "15").unwrap(), json!(15));
        assert_eq!(parse_setting_value("theme", "light").unwrap(), json!("light"));
        assert_eq!(parse_setting_value("theme", "DARK").unwrap(), json!("dark"));
        assert_eq!(parse_setting_value("theme", "auto").unwrap(), json!("auto"));
        assert!(parse_setting_value("theme", "neon").is_err());
        assert!(parse_setting_value("hook", "/bin/true").is_err());
        assert!(parse_setting_value("secret_files", "[]").is_err());
    }

    #[test]
    fn test_parse_launch_opts() {
        let args: Vec<String> = [
            "security",
            "--levels",
            "1,2",
            "--embed-into",
            "0x1234",
            "--since",
            "1700000000000000",
            "--theme",
            "light",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let o = parse_launch_opts(&args).unwrap();
        assert_eq!(o.start_log.as_deref(), Some("security"));
        assert_eq!(o.levels, vec![1, 2]);
        assert_eq!(o.embed_into, Some(0x1234));
        assert_eq!(o.since_usec, Some(1_700_000_000_000_000));
        assert_eq!(o.theme_override.as_deref(), Some("light"));
    }

    #[test]
    fn test_watcher_opt_in_default_off_and_explicit_enable() {
        assert_eq!(watcher_defaults().get("enabled"), Some(&json!(false)));

        let dir = PathBuf::from(format!(
            "/tmp/nfua-eventviewer-optin-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("watcher.json");

        // Missing file -> default off
        assert!(!is_watcher_enabled_at(&cfg));

        // Empty JSON object -> default off
        fs::write(&cfg, "{}").unwrap();
        assert!(!is_watcher_enabled_at(&cfg));

        // Explicitly false -> off
        fs::write(&cfg, r#"{"enabled": false}"#).unwrap();
        assert!(!is_watcher_enabled_at(&cfg));

        // Wrong type -> fail-safe off
        fs::write(&cfg, r#"{"enabled": "true"}"#).unwrap();
        assert!(!is_watcher_enabled_at(&cfg));

        // Explicitly enabled -> on
        fs::write(&cfg, r#"{"enabled": true}"#).unwrap();
        assert!(is_watcher_enabled_at(&cfg));

        let _ = fs::remove_dir_all(&dir);
    }
}
