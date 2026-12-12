//! Automatic updates configuration (`autocfg.py`, `autoconf.py`, `makerauto.py` parity).
//!
//! Reads `/etc/nfua-install/auto.json` and the systemd timer state (`nfua-update.timer`),
//! validates schedule/what/mode settings, writes user-space preferences and the user-level
//! `nfua-maker-check.timer`, and applies system settings via `io.github.nfuaos.Install1.SetAuto`.
//! Strictly refuses live mutations inside automation sessions (agent-session env, see `agent_gate`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Value};

use crate::aptplan;
use crate::deb;
use crate::dpkg;

pub const CONF_PATH: &str = "/etc/nfua-install/auto.json";
pub const STATE_DIR: &str = "/var/lib/nfua-install/auto";
pub const SYSTEM_TIMER: &str = "nfua-update.timer";
pub const MAKER_TIMER: &str = "nfua-maker-check.timer";
pub const MAKER_SERVICE: &str = "nfua-maker-check.service";
pub const DAYS_SHORT: &[&str; 7] = &["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
pub const DAYS_LONG: &[&str; 7] = &[
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoConfig {
    pub enabled: bool,
    pub schedule: String, // "daily" | "weekly"
    pub day: u8,          // 0..=6 (0 = Monday)
    pub time: String,     // "HH:MM"
    pub what: String,     // "security" | "all"
    pub mode: String,     // "notify" | "install"
    pub keep_sets: u8,    // 1..=20
}

impl Default for AutoConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            schedule: "daily".to_string(),
            day: 0,
            time: "03:30".to_string(),
            what: "security".to_string(),
            mode: "notify".to_string(),
            keep_sets: 3,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserAutoPrefs {
    pub flatpak_auto: bool,
    pub maker_updates: bool,
}

#[derive(Debug, Clone)]
pub struct MakerUpdateRow {
    pub id: String,
    pub title: String,
    pub installed: String,
    pub new_version: Option<String>,
    pub why: String,
}

pub fn valid_hhmm(t: &str) -> bool {
    let bytes = t.as_bytes();
    if bytes.len() != 5 || bytes[2] != b':' {
        return false;
    }
    if !bytes[0].is_ascii_digit()
        || !bytes[1].is_ascii_digit()
        || !bytes[3].is_ascii_digit()
        || !bytes[4].is_ascii_digit()
    {
        return false;
    }
    let hh = (bytes[0] - b'0') * 10 + (bytes[1] - b'0');
    let mm = (bytes[3] - b'0') * 10 + (bytes[4] - b'0');
    hh < 24 && mm < 60
}

pub fn validate(cfg: &AutoConfig) -> Result<(), String> {
    if !matches!(cfg.schedule.as_str(), "daily" | "weekly") {
        return Err("schedule must be daily or weekly".to_string());
    }
    if cfg.day > 6 {
        return Err("day must be 0-6 (0 = Monday)".to_string());
    }
    if !valid_hhmm(&cfg.time) {
        return Err("time must be HH:MM".to_string());
    }
    if !matches!(cfg.what.as_str(), "security" | "all") {
        return Err("what must be security or all".to_string());
    }
    if !matches!(cfg.mode.as_str(), "notify" | "install") {
        return Err("mode must be notify or install".to_string());
    }
    if !(1..=20).contains(&cfg.keep_sets) {
        return Err("keep_sets must be 1-20".to_string());
    }
    Ok(())
}

pub fn on_calendar(cfg: &AutoConfig) -> String {
    let when = format!("*-*-* {}:00", cfg.time);
    if cfg.schedule == "weekly" {
        let day = DAYS_SHORT[(cfg.day as usize).min(6)];
        format!("{day} {when}")
    } else {
        when
    }
}

pub fn step_time_minutes(time: &str, delta_mins: i32) -> String {
    let (hh, mm) = if valid_hhmm(time) {
        let b = time.as_bytes();
        (
            ((b[0] - b'0') as i32) * 10 + (b[1] - b'0') as i32,
            ((b[3] - b'0') as i32) * 10 + (b[4] - b'0') as i32,
        )
    } else {
        (3, 30)
    };
    let total = (hh * 60 + mm + delta_mins).rem_euclid(24 * 60);
    format!("{:02}:{:02}", total / 60, total % 60)
}

fn root_join(root: Option<&Path>, abs: &str) -> PathBuf {
    match root {
        Some(r) if !r.as_os_str().is_empty() => r.join(abs.trim_start_matches('/')),
        _ => dpkg::root_path(abs),
    }
}

pub fn timer_installed(root: Option<&Path>) -> bool {
    let a = root_join(root, &format!("/etc/systemd/system/{SYSTEM_TIMER}"));
    let b = root_join(root, &format!("/usr/lib/systemd/system/{SYSTEM_TIMER}"));
    a.is_file() || b.is_file()
}

pub fn timer_enabled() -> bool {
    Command::new("systemctl")
        .args(["is-enabled", SYSTEM_TIMER])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "enabled")
        .unwrap_or(false)
}

pub fn load_config(root: Option<&Path>) -> AutoConfig {
    let path = root_join(root, CONF_PATH);
    let mut cfg = AutoConfig::default();
    let Ok(raw) = fs::read_to_string(&path) else {
        return cfg;
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return cfg;
    };
    if let Some(b) = v.get("enabled").and_then(Value::as_bool) {
        cfg.enabled = b;
    }
    if let Some(s) = v.get("schedule").and_then(Value::as_str) {
        if matches!(s, "daily" | "weekly") {
            cfg.schedule = s.to_string();
        }
    }
    if let Some(d) = v.get("day").and_then(Value::as_u64) {
        if d <= 6 {
            cfg.day = d as u8;
        }
    }
    if let Some(t) = v.get("time").and_then(Value::as_str) {
        if valid_hhmm(t) {
            cfg.time = t.to_string();
        }
    }
    if let Some(w) = v.get("what").and_then(Value::as_str) {
        if matches!(w, "security" | "all") {
            cfg.what = w.to_string();
        }
    }
    if let Some(m) = v.get("mode").and_then(Value::as_str) {
        if matches!(m, "notify" | "install") {
            cfg.mode = m.to_string();
        }
    }
    if let Some(k) = v.get("keep_sets").and_then(Value::as_u64) {
        if (1..=20).contains(&k) {
            cfg.keep_sets = k as u8;
        }
    }
    cfg
}

pub fn last_run(root: Option<&Path>) -> Option<Value> {
    let p = root_join(root, &format!("{STATE_DIR}/last.json"));
    let raw = fs::read_to_string(p).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn user_prefs_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("install")
        .join("auto-user.json")
}

pub fn load_user_prefs_from(path: &Path) -> UserAutoPrefs {
    let Ok(raw) = fs::read_to_string(path) else {
        return UserAutoPrefs {
            flatpak_auto: false,
            maker_updates: maker_timer_present(),
        };
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return UserAutoPrefs::default();
    };
    UserAutoPrefs {
        flatpak_auto: v.get("flatpak_auto").and_then(Value::as_bool).unwrap_or(false),
        maker_updates: v
            .get("maker_updates")
            .and_then(Value::as_bool)
            .unwrap_or_else(maker_timer_present),
    }
}

pub fn load_user_prefs() -> UserAutoPrefs {
    load_user_prefs_from(&user_prefs_path())
}

pub fn save_user_prefs_to(path: &Path, prefs: &UserAutoPrefs) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("Could not create config dir: {e}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    let doc = json!({
        "flatpak_auto": prefs.flatpak_auto,
        "maker_updates": prefs.maker_updates,
    });
    fs::write(&tmp, serde_json::to_string_pretty(&doc).unwrap_or_default())
        .map_err(|e| format!("Could not write user auto prefs: {e}"))?;
    fs::rename(&tmp, path).map_err(|e| format!("Could not save user auto prefs: {e}"))?;
    Ok(())
}

pub fn state_json(root: Option<&Path>) -> Value {
    let cfg = load_config(root);
    let installed = timer_installed(root);
    let timer_on = installed && timer_enabled();
    let prefs = load_user_prefs();
    json!({
        "enabled": cfg.enabled,
        "installed": installed,
        "schedule": cfg.schedule,
        "day": cfg.day,
        "time": cfg.time,
        "what": cfg.what,
        "mode": cfg.mode,
        "keep_sets": cfg.keep_sets,
        "flatpak_auto": prefs.flatpak_auto,
        "maker_updates": prefs.maker_updates,
        "timer": {
            "enabled": timer_on,
            "on_calendar": on_calendar(&cfg),
        },
        "last_run": last_run(root),
    })
}

pub fn summary_line(cfg: &AutoConfig) -> String {
    if !cfg.enabled {
        return "Automatic updates are off.".to_string();
    }
    let when = if cfg.schedule == "weekly" {
        format!("weekly on {} at {}", DAYS_SHORT[(cfg.day as usize).min(6)], cfg.time)
    } else {
        format!("daily at {}", cfg.time)
    };
    let what = if cfg.what == "all" {
        "all updates"
    } else {
        "security updates"
    };
    let mode = if cfg.mode == "install" {
        "install"
    } else {
        "notify only"
    };
    format!("Automatic updates are on ({when}, {what}, {mode}).")
}

pub fn apply_cli_kv(base: &AutoConfig, pairs: &[String]) -> Result<AutoConfig, String> {
    let mut cfg = base.clone();
    for kv in pairs {
        let Some((k, v)) = kv.split_once('=') else {
            return Err(format!(
                "not a setting: {kv} (keys: enabled schedule day time what mode keep_sets)"
            ));
        };
        match k {
            "enabled" => match v.to_ascii_lowercase().as_str() {
                "true" | "on" | "yes" | "1" => cfg.enabled = true,
                "false" | "off" | "no" | "0" => cfg.enabled = false,
                _ => return Err("enabled must be on or off".to_string()),
            },
            "schedule" => cfg.schedule = v.to_string(),
            "day" => {
                if let Some(idx) = DAYS_SHORT
                    .iter()
                    .position(|d| v.get(..3).is_some_and(|p| d.eq_ignore_ascii_case(p)))
                {
                    cfg.day = idx as u8;
                } else {
                    cfg.day = v
                        .parse::<u8>()
                        .map_err(|_| "day must be 0-6 (0 = Monday)".to_string())?;
                }
            }
            "time" => cfg.time = v.to_string(),
            "what" => cfg.what = v.to_string(),
            "mode" => cfg.mode = v.to_string(),
            "keep_sets" => {
                cfg.keep_sets = v
                    .parse::<u8>()
                    .map_err(|_| "keep_sets must be a number (1-20)".to_string())?;
            }
            _ => {
                return Err(format!(
                    "not a setting: {kv} (keys: enabled schedule day time what mode keep_sets)"
                ));
            }
        }
    }
    validate(&cfg)?;
    Ok(cfg)
}

/// Build the JSON payload accepted by `io.github.nfuaos.Install1.SetAuto`.
pub fn set_auto_payload(cfg: &AutoConfig, token: &str) -> Value {
    json!({
        "token": token,
        "settings": {
            "enabled": cfg.enabled,
            "schedule": cfg.schedule,
            "day": cfg.day,
            "time": cfg.time,
            "what": cfg.what,
            "mode": cfg.mode,
            "keep_sets": cfg.keep_sets,
        }
    })
}

/// Apply automatic update settings via `SetAuto` D-Bus helper + user preferences + maker timer.
/// Strictly refuses live writes in automation sessions!
pub fn apply_settings(cfg: &AutoConfig, prefs: &UserAutoPrefs) -> Result<Value, String> {
    validate(cfg)?;
    if let Some(why) = aptplan::automation_refusal() {
        return Err(why.to_string());
    }
    let tok = deb::new_token();
    let payload = set_auto_payload(cfg, &tok);
    let res = deb::call_helper_method("SetAuto", &payload)?;
    if deb::helper_ok(&res) {
        let _ = save_user_prefs_to(&user_prefs_path(), prefs);
        let want_maker = cfg.enabled && prefs.maker_updates;
        let _ = sync_maker_timer_in(&user_systemd_dir(), &default_launcher_path(), cfg, want_maker, true);
    }
    Ok(res)
}

// --------------------------------------------------------------------------- makerauto.py parity
pub fn user_systemd_dir() -> PathBuf {
    paths::xdg_base(XdgKind::Config).join("systemd").join("user")
}

pub fn default_launcher_path() -> PathBuf {
    paths::home_dir().join(".local/bin/nfua-install")
}

pub fn maker_timer_present() -> bool {
    user_systemd_dir().join(MAKER_TIMER).is_file()
}

pub fn maker_unit_texts(cfg: &AutoConfig, launcher: &Path) -> (String, String) {
    let svc = format!(
        "[Unit]\nDescription=App Installer: ask the makers of your programs for new versions (no download)\n\n\
         [Service]\nType=oneshot\nExecStart={} --maker-updates --check --notify\nNice=10\nTimeoutStartSec=5min\n",
        launcher.display()
    );
    let tim = format!(
        "[Unit]\nDescription=App Installer: makers' updates on the automatic-updates schedule\n\n\
         [Timer]\nOnCalendar={}\nRandomizedDelaySec=30min\nPersistent=true\n\n\
         [Install]\nWantedBy=timers.target\n",
        on_calendar(cfg)
    );
    (svc, tim)
}

fn run_user_systemctl(args: &[&str]) -> bool {
    Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn sync_maker_timer_in(
    unit_dir: &Path,
    launcher: &Path,
    cfg: &AutoConfig,
    want_on: bool,
    run_systemctl: bool,
) -> Result<Value, String> {
    let svc_path = unit_dir.join(MAKER_SERVICE);
    let tim_path = unit_dir.join(MAKER_TIMER);
    if want_on {
        let (svc, tim) = maker_unit_texts(cfg, launcher);
        let old_svc = fs::read_to_string(&svc_path).ok();
        let old_tim = fs::read_to_string(&tim_path).ok();
        if old_svc.as_deref() == Some(svc.as_str()) && old_tim.as_deref() == Some(tim.as_str()) {
            return Ok(json!({"on": true, "changed": false}));
        }
        fs::create_dir_all(unit_dir).map_err(|e| format!("Could not create systemd user dir: {e}"))?;
        let svc_tmp = unit_dir.join(format!("{MAKER_SERVICE}.tmp"));
        let tim_tmp = unit_dir.join(format!("{MAKER_TIMER}.tmp"));
        fs::write(&svc_tmp, svc).map_err(|e| format!("Could not write service unit: {e}"))?;
        fs::rename(&svc_tmp, &svc_path).map_err(|e| format!("Could not place service unit: {e}"))?;
        fs::write(&tim_tmp, tim).map_err(|e| format!("Could not write timer unit: {e}"))?;
        fs::rename(&tim_tmp, &tim_path).map_err(|e| format!("Could not place timer unit: {e}"))?;
        if run_systemctl {
            let _ = run_user_systemctl(&["daemon-reload"]);
            let _ = run_user_systemctl(&["enable", "--now", MAKER_TIMER]);
        }
        return Ok(json!({"on": true, "changed": true}));
    }
    if !svc_path.exists() && !tim_path.exists() {
        return Ok(json!({"on": false, "changed": false}));
    }
    if run_systemctl {
        let _ = run_user_systemctl(&["disable", "--now", MAKER_TIMER]);
    }
    let _ = fs::remove_file(&svc_path);
    let _ = fs::remove_file(&tim_path);
    if run_systemctl {
        let _ = run_user_systemctl(&["daemon-reload"]);
    }
    Ok(json!({"on": false, "changed": true}))
}

pub fn sync_maker_timer() -> Result<Value, String> {
    if let Some(why) = aptplan::automation_refusal() {
        return Err(why.to_string());
    }
    let cfg = load_config(None);
    let want = cfg.enabled && timer_installed(None) && timer_enabled();
    sync_maker_timer_in(&user_systemd_dir(), &default_launcher_path(), &cfg, want, true)
}

pub fn saved_maker_updates() -> Value {
    let p = paths::xdg_base(XdgKind::State)
        .join("nfua")
        .join("install")
        .join("maker-updates.json");
    if let Ok(raw) = fs::read_to_string(&p) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            return v;
        }
    }
    json!({"checked": null, "rows": [], "problems": []})
}

pub fn notify_maker_updates(rows: &[MakerUpdateRow]) -> bool {
    let newer: Vec<&MakerUpdateRow> = rows.iter().filter(|r| r.new_version.is_some()).collect();
    if newer.is_empty() {
        return false;
    }
    let body = if newer.len() == 1 {
        let r = newer[0];
        format!(
            "{} {} is out (you have {}). Open App Installer > Updates to install it.",
            r.title,
            r.new_version.as_deref().unwrap_or(""),
            r.installed
        )
    } else {
        let names: Vec<&str> = newer.iter().map(|r| r.title.as_str()).collect();
        format!(
            "New versions of {}. Open App Installer > Updates to install them.",
            names.join(", ")
        )
    };
    Command::new("notify-send")
        .args([
            "--app-name=App Installer",
            "--icon=nfua-install",
            "Program updates",
            &body,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}
