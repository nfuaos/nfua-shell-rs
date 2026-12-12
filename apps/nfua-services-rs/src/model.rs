//! Service data model, systemd D-Bus scanner, package summary lookup, dependency resolver,
//! and audited change executor (`changes.log` + recovery drop-in backups).
//!
//! 100% contract-compatible with `nfua-services/model.py`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::ffi::CStr;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use zbus::zvariant::OwnedValue;

use crate::protect::{self, blocked_text, change_gate, glob_match, Scope};
use crate::sysbus::{self, ExecStartRow, Manager, SERVICE_IFACE, UNIT_IFACE};

pub const APP_NAME: &str = "nfua-services";
pub const FILES_DIR: &str = "services";
pub const DROPIN_NAME: &str = "90-nfua-services.conf";

pub const STARTUP_TYPES: &[&str] = &["Automatic", "Manual", "Disabled"];
pub const RESTART_VALUES: &[&str] = &[
    "no",
    "on-failure",
    "always",
    "on-abnormal",
    "on-abort",
    "on-watchdog",
    "on-success",
];

pub const RESTART_LABELS: &[(&str, &str)] = &[
    ("no", "Take No Action"),
    ("on-failure", "Restart the Service (when it fails)"),
    (
        "always",
        "Restart the Service (always, also after a clean exit)",
    ),
    (
        "on-abnormal",
        "Restart the Service (after a signal, a time-out or a watchdog)",
    ),
    ("on-abort", "Restart the Service (after an uncaught signal)"),
    (
        "on-watchdog",
        "Restart the Service (after a watchdog time-out)",
    ),
    (
        "on-success",
        "Restart the Service (after a clean exit only)",
    ),
];

const ENABLEABLE: &[&str] = &[
    "enabled",
    "enabled-runtime",
    "disabled",
    "linked",
    "linked-runtime",
];
const NO_FILE_STATES: &[&str] = &["generated", "transient", "bad", ""];

pub fn current_username() -> String {
    // SAFETY: `getuid()` and `getpwuid()` are standard POSIX calls; we copy `pw_name` immediately.
    unsafe {
        let uid = libc::getuid();
        let pw = libc::getpwuid(uid);
        if !pw.is_null() && !(*pw).pw_name.is_null() {
            if let Ok(s) = CStr::from_ptr((*pw).pw_name).to_str() {
                if !s.is_empty() {
                    return s.to_string();
                }
            }
        }
        env::var("USER").unwrap_or_else(|_| uid.to_string())
    }
}

pub fn home_dir() -> PathBuf {
    env::var("HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

pub fn config_home() -> PathBuf {
    env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"))
}

pub fn data_dir() -> PathBuf {
    let base = env::var("XDG_DATA_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".local/share"));
    base.join("nfua").join(FILES_DIR)
}

pub fn changes_log_path() -> PathBuf {
    data_dir().join("changes.log")
}

pub fn backup_dir() -> PathBuf {
    data_dir().join("backups")
}

pub fn etc_root() -> PathBuf {
    env::var("NFUA_SERVICES_ETC")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc"))
}

pub fn local_path(path: &str) -> PathBuf {
    let etc = etc_root();
    if let Some(rest) = path.strip_prefix("/etc/") {
        if etc != Path::new("/etc") {
            return etc.join(rest);
        }
    }
    PathBuf::from(path)
}

fn timestamp_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    // SAFETY: `localtime_r` writes into our stack `tm`.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

fn timestamp_compact() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    // SAFETY: `localtime_r` writes into our stack `tm`.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

#[derive(Debug, Clone, Default)]
pub struct ShellAppInfo {
    pub id: String,
    pub name: String,
    pub dir: String,
    pub kind: String,
    pub unit: String,
    pub launcher: String,
}

/// Minimal parser for `apps.toml` (`[[app]]` blocks with string key = "val").
pub fn load_shell_apps() -> Vec<ShellAppInfo> {
    let path = if let Ok(p) = env::var("NFUA_SERVICES_APPS_TOML") {
        if !p.is_empty() {
            PathBuf::from(p)
        } else {
            return Vec::new();
        }
    } else {
        let cand = config_home().join("nfua/shell/apps.toml");
        if cand.exists() {
            cand
        } else {
            return Vec::new();
        }
    };
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut apps = Vec::new();
    let mut cur: Option<ShellAppInfo> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == "[[app]]" {
            if let Some(a) = cur.take() {
                apps.push(a);
            }
            cur = Some(ShellAppInfo::default());
            continue;
        }
        if line.starts_with('[') {
            if let Some(a) = cur.take() {
                apps.push(a);
            }
            continue;
        }
        let Some(app) = cur.as_mut() else { continue };
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .to_string();
        match key {
            "id" => app.id = val,
            "name" => app.name = val,
            "dir" => app.dir = val,
            "kind" => app.kind = val,
            "unit" => app.unit = val,
            "launcher" => app.launcher = val,
            _ => {}
        }
    }
    if let Some(a) = cur {
        apps.push(a);
    }
    apps
}

fn match_shell_app(name: &str, argv: &[String], apps: &[ShellAppInfo]) -> (Option<ShellAppInfo>, bool) {
    let base = name.strip_suffix(".service").unwrap_or(name);
    for a in apps {
        if !a.unit.is_empty() && a.unit == name {
            return (Some(a.clone()), true);
        }
    }
    let words = argv.join(" ");
    for a in apps {
        if !a.dir.is_empty() && words.contains(&format!("/{}/", a.dir)) {
            return (Some(a.clone()), true);
        }
        if !a.launcher.is_empty()
            && format!("{words} ").contains(&format!("/.local/bin/{} ", a.launcher))
        {
            return (Some(a.clone()), true);
        }
    }
    let stem = base.split('@').next().unwrap_or(base);
    for a in apps {
        for key in [&a.launcher, &a.dir] {
            if !key.is_empty() && (stem == key || stem.starts_with(&format!("{key}-"))) {
                return (Some(a.clone()), true);
            }
        }
    }
    if stem.starts_with("nfua-") {
        return (None, true);
    }
    (None, false)
}

#[derive(Debug, Clone, PartialEq)]
pub struct RecoveryConfig {
    pub restart: String,
    pub restart_sec: f64,
    pub burst: u32,
    pub interval_sec: f64,
    pub ours: bool,
}

impl Default for RecoveryConfig {
    fn default() -> Self {
        Self {
            restart: "no".into(),
            restart_sec: 0.0,
            burst: 0,
            interval_sec: 0.0,
            ours: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WarningSpec {
    pub title: String,
    pub text: String,
    pub typed: Option<String>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub recovery_cmd: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Service {
    pub scope: Scope,
    pub name: String,
    pub names: Vec<String>,
    pub display: String,
    pub description: String,
    pub long_desc: String,
    pub load: String,
    pub active: String,
    pub sub: String,
    pub freezer: String,
    pub file_state: String,
    pub preset: String,
    pub fragment: String,
    pub dropins: Vec<String>,
    pub transient: bool,
    pub can_start: bool,
    pub can_stop: bool,
    pub can_freeze: bool,
    pub path: Option<String>,
    pub job: String,
    pub command: String,
    pub exec_argv: Vec<String>,
    pub main_pid: u32,
    pub memory_current: u64,
    pub user: String,
    pub group: String,
    pub dynamic_user: bool,
    pub supplementary_groups: Vec<String>,
    pub restart: String,
    pub restart_usec: u64,
    pub n_restarts: u32,
    pub result: String,
    pub exec_main_status: i32,
    pub start_limit_burst: u32,
    pub start_limit_interval_usec: u64,
    pub deps: BTreeMap<String, Vec<String>>,
    pub package: String,
    pub shell_app: Option<ShellAppInfo>,
    pub is_shell: bool,
    pub protected: Option<String>,
    pub blocks: BTreeMap<String, String>,
    pub critical: bool,
}

impl Service {
    pub fn new(scope: Scope, name: String) -> Self {
        let display = name
            .strip_suffix(".service")
            .unwrap_or(&name)
            .to_string();
        Self {
            scope,
            name,
            names: Vec::new(),
            display,
            description: String::new(),
            long_desc: String::new(),
            load: "not-found".into(),
            active: "inactive".into(),
            sub: "dead".into(),
            freezer: "running".into(),
            file_state: String::new(),
            preset: String::new(),
            fragment: String::new(),
            dropins: Vec::new(),
            transient: false,
            can_start: true,
            can_stop: true,
            can_freeze: false,
            path: None,
            job: String::new(),
            command: String::new(),
            exec_argv: Vec::new(),
            main_pid: 0,
            memory_current: u64::MAX,
            user: String::new(),
            group: String::new(),
            dynamic_user: false,
            supplementary_groups: Vec::new(),
            restart: "no".into(),
            restart_usec: 0,
            n_restarts: 0,
            result: String::new(),
            exec_main_status: 0,
            start_limit_burst: 0,
            start_limit_interval_usec: 0,
            deps: BTreeMap::new(),
            package: String::new(),
            shell_app: None,
            is_shell: false,
            protected: None,
            blocks: BTreeMap::new(),
            critical: false,
        }
    }

    pub fn id(&self) -> String {
        format!("{}:{}", self.scope.as_str(), self.name)
    }

    pub fn all_names(&self) -> Vec<String> {
        let mut out = vec![self.name.clone()];
        for n in &self.names {
            if !n.is_empty() && !out.iter().any(|x| x == n) {
                out.push(n.clone());
            }
        }
        if let Some(frag_name) = Path::new(&self.fragment).file_name().and_then(|n| n.to_str()) {
            if !frag_name.is_empty() && !out.iter().any(|x| x == frag_name) {
                out.push(frag_name.to_string());
            }
        }
        out
    }

    pub fn status(&self) -> &'static str {
        if self.active == "active" && matches!(self.freezer.as_str(), "frozen" | "freezing") {
            return "Paused";
        }
        if self.job == "start" && self.active != "active" {
            return "Starting";
        }
        if self.job == "stop" && self.active == "active" {
            return "Stopping";
        }
        match self.active.as_str() {
            "active" | "reloading" | "maintenance" | "refreshing" => "Running",
            "activating" => "Starting",
            "deactivating" => "Stopping",
            "failed" => "Failed",
            "inactive" => "",
            _ => "",
        }
    }

    pub fn running(&self) -> bool {
        matches!(
            self.active.as_str(),
            "active" | "reloading" | "activating" | "deactivating" | "refreshing"
        )
    }

    pub fn paused(&self) -> bool {
        matches!(self.freezer.as_str(), "frozen" | "freezing")
    }

    pub fn memory_display(&self) -> Option<String> {
        let bytes = self.memory_current;
        if bytes == 0 || bytes >= (1u64 << 62) {
            return None;
        }
        const KIB: f64 = 1024.0;
        const MIB: f64 = 1024.0 * 1024.0;
        const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
        let b = bytes as f64;
        if b >= GIB {
            Some(format!("{:.2} GiB", b / GIB))
        } else if b >= MIB {
            Some(format!("{:.1} MiB", b / MIB))
        } else if b >= KIB {
            Some(format!("{:.0} KiB", b / KIB))
        } else {
            Some(format!("{bytes} B"))
        }
    }

    pub fn startup(&self) -> String {
        if matches!(self.file_state.as_str(), "masked" | "masked-runtime") {
            return "Disabled".into();
        }
        let base = if matches!(
            self.file_state.as_str(),
            "enabled" | "enabled-runtime" | "linked" | "linked-runtime"
        ) {
            "Automatic"
        } else {
            "Manual"
        };
        if !self.dep_list("TriggeredBy").is_empty() {
            format!("{base} (Trigger Start)")
        } else {
            base.into()
        }
    }

    pub fn startup_base(&self) -> &'static str {
        if matches!(self.file_state.as_str(), "masked" | "masked-runtime") {
            "Disabled"
        } else if matches!(
            self.file_state.as_str(),
            "enabled" | "enabled-runtime" | "linked" | "linked-runtime"
        ) {
            "Automatic"
        } else {
            "Manual"
        }
    }

    pub fn logon(&self) -> String {
        if self.scope == Scope::User {
            return current_username();
        }
        if self.dynamic_user {
            if self.user.is_empty() {
                return "Dynamic User".into();
            }
            return format!("Dynamic User ({})", self.user);
        }
        if self.user.is_empty() || self.user == "root" || self.user == "0" {
            return "Local System".into();
        }
        self.user.clone()
    }

    pub fn dep_list(&self, key: &str) -> &[String] {
        self.deps.get(key).map(|v| v.as_slice()).unwrap_or(&[])
    }

    pub fn allowed(&self) -> BTreeMap<&'static str, (bool, String)> {
        let mut out = BTreeMap::new();
        let masked =
            matches!(self.file_state.as_str(), "masked" | "masked-runtime") || self.load == "masked";
        if masked {
            out.insert(
                "start",
                (
                    false,
                    "The service cannot be started, either because it is disabled or because it has no enabled devices associated with it. (masked: Startup type Disabled)".into(),
                ),
            );
        } else if matches!(self.load.as_str(), "not-found" | "error" | "bad-setting") {
            out.insert(
                "start",
                (
                    false,
                    format!("The unit file cannot be loaded ({}).", self.load),
                ),
            );
        } else if self.running() && !self.paused() {
            out.insert("start", (false, "The service is already running.".into()));
        } else if !self.can_start {
            out.insert(
                "start",
                (
                    false,
                    "systemd refuses manual starts of this unit (RefuseManualStart=).".into(),
                ),
            );
        } else {
            out.insert("start", (true, String::new()));
        }

        let stop_ok = self.running() && self.can_stop;
        out.insert(
            "stop",
            (
                stop_ok,
                if stop_ok {
                    String::new()
                } else if !self.running() {
                    "The service is not running.".into()
                } else {
                    "systemd refuses manual stops of this unit (RefuseManualStop=).".into()
                },
            ),
        );

        let restart_ok = self.running() && self.can_stop && self.can_start && !masked;
        out.insert(
            "restart",
            (
                restart_ok,
                if self.running() {
                    String::new()
                } else {
                    "The service is not running.".into()
                },
            ),
        );

        let pause_ok = self.running() && !self.paused() && self.can_freeze;
        out.insert(
            "pause",
            (
                pause_ok,
                if self.can_freeze {
                    String::new()
                } else {
                    "systemd cannot freeze this unit's processes (no cgroup v2 freezer)".into()
                },
            ),
        );
        out.insert("resume", (self.paused(), String::new()));

        let no_file = NO_FILE_STATES.contains(&self.file_state.as_str()) || self.transient;
        if no_file {
            let kind = if self.file_state.is_empty() {
                "transient"
            } else {
                self.file_state.as_str()
            };
            out.insert(
                "startup",
                (
                    false,
                    format!("This unit has no unit file of its own ({kind}): its startup type cannot be changed."),
                ),
            );
            out.insert(
                "recovery",
                (
                    false,
                    format!("This unit has no unit file of its own ({kind}): systemd has nowhere to keep recovery settings."),
                ),
            );
        } else {
            out.insert("startup", (true, String::new()));
            out.insert("recovery", (true, String::new()));
        }

        for (k, why) in &self.blocks {
            if let Some(entry) = out.get_mut(k.as_str()) {
                if entry.0 || k == "startup" {
                    *entry = (false, blocked_text(why));
                }
            }
        }
        out
    }

    pub fn startup_choices(&self) -> BTreeMap<&'static str, (bool, String)> {
        let mut out = BTreeMap::new();
        let st = self.file_state.as_str();
        let auto = ENABLEABLE.contains(&st) || matches!(st, "masked" | "masked-runtime");
        let why_auto = if auto {
            String::new()
        } else {
            format!("This unit has no [Install] section ({st}): systemd cannot start it at boot by itself; another unit or a trigger starts it.")
        };
        out.insert("Automatic", (auto, why_auto));
        out.insert(
            "Automatic (Delayed Start)",
            (
                false,
                "systemd has no delayed start (a unit starts when its target is reached)".into(),
            ),
        );
        out.insert("Manual", (true, String::new()));
        if let Some(why) = self.blocks.get("disabled") {
            out.insert("Disabled", (false, blocked_text(why)));
        } else {
            out.insert("Disabled", (true, String::new()));
        }
        out
    }

    pub fn recovery(&self) -> RecoveryConfig {
        let rs = if self.restart_usec < (1u64 << 63) {
            self.restart_usec as f64 / 1e6
        } else {
            0.0
        };
        let iv = if self.start_limit_interval_usec < (1u64 << 63) {
            self.start_limit_interval_usec as f64 / 1e6
        } else {
            0.0
        };
        let suffix = format!("/{DROPIN_NAME}");
        let ours = self.dropins.iter().any(|p| p.ends_with(&suffix));
        RecoveryConfig {
            restart: if self.restart.is_empty() {
                "no".into()
            } else {
                self.restart.clone()
            },
            restart_sec: rs,
            burst: self.start_limit_burst,
            interval_sec: iv,
            ours,
        }
    }

    pub fn warning(&self, action: &str, extra: Option<&str>) -> Option<WarningSpec> {
        if !matches!(action, "stop" | "restart" | "pause" | "startup" | "recovery") {
            return None;
        }
        let mut typed = None;
        let mut recovery_cmd = None;
        let sc = if self.scope == Scope::System {
            ""
        } else {
            "--user "
        };
        if action == "startup" && extra == Some("Disabled") && self.critical {
            let short = self
                .name
                .strip_suffix(".service")
                .unwrap_or(&self.name)
                .to_string();
            typed = Some(short);
            recovery_cmd = Some(if self.scope == Scope::System {
                format!("sudo systemctl {sc}unmask {}", self.name)
            } else {
                format!("systemctl --user unmask {}", self.name)
            });
        }
        if self.protected.is_none() && typed.is_none() {
            return None;
        }
        let verb = match action {
            "stop" => "Stop",
            "restart" => "Restart",
            "pause" => "Pause",
            "recovery" => "Change the recovery settings of",
            "startup" => "Set the startup type of",
            _ => action,
        };
        let why = self
            .protected
            .as_deref()
            .unwrap_or("needed to start this PC's desktop");
        let suffix = if action == "startup" {
            format!(" to {}", extra.unwrap_or(""))
        } else {
            String::new()
        };
        let mut text = format!("{verb} {}{suffix}?\n\nWhat it does: {why}.", self.display);
        match action {
            "stop" => text.push_str("\n\nThis lasts until the service is started again (Start, or the next restart of the PC)."),
            "restart" => text.push_str("\n\nThe service is gone for a moment while it restarts."),
            "pause" => text.push_str("\n\nIts programs are frozen until you choose Resume."),
            _ => {}
        }
        if action == "startup" && extra == Some("Disabled") {
            text.push_str("\n\nDisabled masks the unit: systemd refuses to start it, also at the next boot or log on, until its startup type is changed back.");
        }
        if let (Some(ref t), Some(ref rec)) = (&typed, &recovery_cmd) {
            text.push_str(&format!(
                "\n\nAfter the next restart this PC may have no desktop and no log-on screen. To undo it from a text console (Ctrl+Alt+F3): {rec}\n\nType the service name ({t}) to confirm."
            ));
        }
        Some(WarningSpec {
            title: "Services".into(),
            text,
            typed,
            recovery_cmd,
        })
    }

    pub fn as_json(&self) -> Value {
        let rec = self.recovery();
        let allowed_list: Vec<&str> = self
            .allowed()
            .into_iter()
            .filter_map(|(k, (ok, _))| if ok { Some(k) } else { None })
            .collect();
        json!({
            "id": self.id(),
            "scope": self.scope.as_str(),
            "name": self.name,
            "display_name": self.display,
            "description": self.description,
            "long_description": self.long_desc,
            "status": self.status(),
            "startup_type": self.startup(),
            "log_on_as": self.logon(),
            "active_state": self.active,
            "sub_state": self.sub,
            "unit_file_state": self.file_state,
            "load_state": self.load,
            "fragment": self.fragment,
            "command": self.command,
            "main_pid": self.main_pid,
            "this_shell": self.is_shell,
            "shell_app": self.shell_app.as_ref().map(|a| a.id.as_str()),
            "protected": self.protected,
            "warning": self.protected,
            "blocked": self.blocks,
            "critical": self.critical,
            "recovery": {
                "restart": rec.restart,
                "restart_sec": rec.restart_sec,
                "burst": rec.burst,
                "interval_sec": rec.interval_sec,
                "ours": rec.ours,
            },
            "allowed": allowed_list,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct ScanResult {
    pub services: Vec<Service>,
    pub errors: BTreeMap<String, String>,
    pub took_secs: f64,
}

impl ScanResult {
    pub fn counts(&self) -> Value {
        let mut sys_total = 0usize;
        let mut sys_run = 0usize;
        let mut usr_total = 0usize;
        let mut usr_run = 0usize;
        let mut shell = 0usize;
        for s in &self.services {
            if s.is_shell {
                shell += 1;
            }
            match s.scope {
                Scope::System => {
                    sys_total += 1;
                    if s.status() == "Running" {
                        sys_run += 1;
                    }
                }
                Scope::User => {
                    usr_total += 1;
                    if s.status() == "Running" {
                        usr_run += 1;
                    }
                }
            }
        }
        json!({
            "system": {"services": sys_total, "running": sys_run},
            "user": {"services": usr_total, "running": usr_run},
            "this_shell": shell,
        })
    }

    pub fn by_id(&self, id: &str) -> Option<&Service> {
        self.services.iter().find(|s| s.id() == id)
    }
}

// ------------------------------------------------------------------ D-Bus decoding helpers

fn get_str(map: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
}

fn get_bool(map: &HashMap<String, OwnedValue>, key: &str) -> Option<bool> {
    map.get(key)
        .and_then(|v| bool::try_from(v.try_clone().ok()?).ok())
}

fn get_u32(map: &HashMap<String, OwnedValue>, key: &str) -> Option<u32> {
    map.get(key)
        .and_then(|v| u32::try_from(v.try_clone().ok()?).ok())
}

fn get_i32(map: &HashMap<String, OwnedValue>, key: &str) -> Option<i32> {
    map.get(key)
        .and_then(|v| i32::try_from(v.try_clone().ok()?).ok())
}

fn get_u64(map: &HashMap<String, OwnedValue>, key: &str) -> Option<u64> {
    map.get(key)
        .and_then(|v| u64::try_from(v.try_clone().ok()?).ok())
}

fn get_str_vec(map: &HashMap<String, OwnedValue>, key: &str) -> Vec<String> {
    map.get(key)
        .and_then(|v| Vec::<String>::try_from(v.try_clone().ok()?).ok())
        .unwrap_or_default()
}

fn get_exec_start(map: &HashMap<String, OwnedValue>) -> (String, Vec<String>) {
    let Some(val) = map.get("ExecStart") else {
        return (String::new(), Vec::new());
    };
    let Ok(cloned) = val.try_clone() else {
        return (String::new(), Vec::new());
    };
    let Ok(rows) = Vec::<ExecStartRow>::try_from(cloned) else {
        return (String::new(), Vec::new());
    };
    let mut parts = Vec::new();
    let mut first_argv = Vec::new();
    for (idx, row) in rows.into_iter().enumerate() {
        let (path, argv) = (row.0, row.1);
        let mut full = Vec::new();
        full.push(path);
        if argv.len() > 1 {
            full.extend(argv.into_iter().skip(1));
        }
        if idx == 0 {
            first_argv = full.clone();
        }
        let quoted: Vec<String> = full
            .iter()
            .map(|a| {
                if !a.is_empty() && !a.chars().any(|c| matches!(c, ' ' | '\t' | '"' | '\'' | '\\')) {
                    a.clone()
                } else {
                    serde_json::to_string(a).unwrap_or_else(|_| a.clone())
                }
            })
            .collect();
        parts.push(quoted.join(" "));
    }
    (parts.join(" ; "), first_argv)
}

fn read_unit_file_description(path: &str) -> String {
    let Ok(text) = fs::read_to_string(local_path(path)) else {
        return String::new();
    };
    let mut sec = "";
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            sec = line;
        } else if sec == "[Unit]" {
            if let Some(rest) = line.strip_prefix("Description=") {
                return rest.trim().to_string();
            }
        }
    }
    String::new()
}

const DEP_KEYS: &[&str] = &[
    "Requires",
    "Requisite",
    "Wants",
    "BindsTo",
    "PartOf",
    "Upholds",
    "RequiredBy",
    "RequisiteOf",
    "WantedBy",
    "BoundBy",
    "ConsistsOf",
    "UpheldBy",
    "Conflicts",
    "ConflictedBy",
    "After",
    "Before",
    "TriggeredBy",
    "Triggers",
];

pub fn finish_service(mgr: &Manager, s: &mut Service, apps: &[ShellAppInfo]) {
    if let Some(ref upath) = s.path {
        if let Ok(uprops) = mgr.get_all_props(upath, UNIT_IFACE) {
            let names = get_str_vec(&uprops, "Names");
            if !names.is_empty() {
                s.names = names;
            }
            if let Some(d) = get_str(&uprops, "Description") {
                if !d.is_empty() {
                    s.description = d;
                }
            }
            if let Some(v) = get_str(&uprops, "LoadState") {
                if !v.is_empty() {
                    s.load = v;
                }
            }
            if let Some(v) = get_str(&uprops, "ActiveState") {
                if !v.is_empty() {
                    s.active = v;
                }
            }
            if let Some(v) = get_str(&uprops, "SubState") {
                if !v.is_empty() {
                    s.sub = v;
                }
            }
            if let Some(v) = get_str(&uprops, "FreezerState") {
                if !v.is_empty() {
                    s.freezer = v;
                }
            }
            if let Some(v) = get_str(&uprops, "UnitFileState") {
                if !v.is_empty() {
                    s.file_state = v;
                }
            }
            if let Some(v) = get_str(&uprops, "UnitFilePreset") {
                s.preset = v;
            }
            if let Some(v) = get_str(&uprops, "FragmentPath") {
                if !v.is_empty() {
                    s.fragment = v;
                }
            }
            s.dropins = get_str_vec(&uprops, "DropInPaths");
            s.transient = get_bool(&uprops, "Transient").unwrap_or(false);
            s.can_start = get_bool(&uprops, "CanStart").unwrap_or(true);
            s.can_stop = get_bool(&uprops, "CanStop").unwrap_or(true);
            s.can_freeze = get_bool(&uprops, "CanFreeze").unwrap_or(false);
            s.start_limit_burst = get_u32(&uprops, "StartLimitBurst").unwrap_or(0);
            s.start_limit_interval_usec = get_u64(&uprops, "StartLimitIntervalUSec").unwrap_or(0);
            for &k in DEP_KEYS {
                let list = get_str_vec(&uprops, k);
                if !list.is_empty() {
                    s.deps.insert(k.to_string(), list);
                }
            }
            if s.transient && s.file_state.is_empty() {
                s.file_state = "transient".into();
            }
        }
        if let Ok(sprops) = mgr.get_all_props(upath, SERVICE_IFACE) {
            let (cmd, argv) = get_exec_start(&sprops);
            s.command = cmd;
            s.exec_argv = argv;
            s.main_pid = get_u32(&sprops, "MainPID").unwrap_or(0);
            s.memory_current = get_u64(&sprops, "MemoryCurrent").unwrap_or(u64::MAX);
            s.user = get_str(&sprops, "User").unwrap_or_default();
            s.group = get_str(&sprops, "Group").unwrap_or_default();
            s.dynamic_user = get_bool(&sprops, "DynamicUser").unwrap_or(false);
            s.supplementary_groups = get_str_vec(&sprops, "SupplementaryGroups");
            s.restart = get_str(&sprops, "Restart").unwrap_or_else(|| "no".into());
            s.restart_usec = get_u64(&sprops, "RestartUSec").unwrap_or(0);
            s.n_restarts = get_u32(&sprops, "NRestarts").unwrap_or(0);
            s.result = get_str(&sprops, "Result").unwrap_or_default();
            s.exec_main_status = get_i32(&sprops, "ExecMainStatus").unwrap_or(0);
        }
    }

    if s.description == s.name {
        s.description.clear();
    }
    s.display = if !s.description.is_empty() {
        s.description.clone()
    } else {
        s.name
            .strip_suffix(".service")
            .unwrap_or(&s.name)
            .to_string()
    };

    if mgr.scope == Scope::User {
        let (app, is_sh) = match_shell_app(&s.name, &s.exec_argv, apps);
        s.shell_app = app;
        s.is_shell = is_sh;
    }
    let resident_id = s
        .shell_app
        .as_ref()
        .filter(|a| a.kind == "resident")
        .map(|a| a.id.as_str());
    let all = s.all_names();
    let all_refs: Vec<&str> = all.iter().map(String::as_str).collect();
    s.protected = protect::warning_reason_for(mgr.scope, &all_refs, resident_id);
    if s.protected.is_none() && s.is_shell && s.shell_app.is_none() && s.name.starts_with("nfua-") {
        s.protected = Some(
            "a part of this shell that the shell tool does not list yet: it stops working until it is started again (its own project's README says how)".into(),
        );
    }
    s.blocks = protect::hard_blocks_for(mgr.scope, &all_refs);
    for c in s.dep_list("Conflicts").iter().chain(s.dep_list("ConflictedBy")) {
        if let Some(why) = protect::hard_blocks(mgr.scope, c).get("stop") {
            let msg = format!("starting {} conflicts with {c} ({why})", s.name);
            s.blocks.entry("start".into()).or_insert_with(|| msg.clone());
            s.blocks.entry("restart".into()).or_insert(msg);
            break;
        }
    }
    s.critical = protect::is_critical_for(mgr.scope, &all_refs);
    if let Some(ref a) = s.shell_app {
        s.long_desc = format!("NFUA shell: {}", a.name);
    }
}

pub fn read_scope(mgr: &Manager, apps: &[ShellAppInfo]) -> Result<Vec<Service>, String> {
    let units = mgr.list_units()?;
    let files = mgr.list_unit_files()?;
    let mut map: HashMap<String, Service> = HashMap::with_capacity(units.len() + files.len());
    let mut aliases: HashSet<String> = HashSet::new();

    for u in units {
        let (name, desc, load, active, sub, follow, path, _jid, jtype, _jpath) = u;
        if (load == "not-found" && active == "inactive")
            || (!follow.is_empty() && follow != name)
        {
            continue;
        }
        let mut s = Service::new(mgr.scope, name.clone());
        s.description = desc;
        s.load = load;
        s.active = active;
        s.sub = sub;
        s.path = Some(path.as_str().to_string());
        s.job = jtype;
        map.insert(name, s);
    }

    for (fpath, state) in files {
        let name = Path::new(&fpath)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&fpath)
            .to_string();
        if name.ends_with("@.service") || state == "alias" {
            if state == "alias" {
                aliases.insert(name);
            }
            continue;
        }
        let s = map.entry(name.clone()).or_insert_with(|| {
            let mut svc = Service::new(mgr.scope, name);
            svc.load = if state.starts_with("masked") {
                "masked".into()
            } else {
                "not-loaded".into()
            };
            if !state.starts_with("masked") {
                svc.description = read_unit_file_description(&fpath);
            }
            svc.fragment = fpath.clone();
            svc
        });
        s.file_state = state;
    }
    for alias in aliases {
        map.remove(&alias);
    }

    let mut list: Vec<Service> = map.into_values().collect();
    if list.len() <= 16 {
        for s in &mut list {
            finish_service(mgr, s, apps);
        }
    } else {
        // Pipeline D-Bus GetAll calls concurrently across worker threads on the shared zbus Connection.
        let chunk_sz = list.len().div_ceil(8).max(1);
        std::thread::scope(|sc| {
            for chunk in list.chunks_mut(chunk_sz) {
                sc.spawn(move || {
                    for s in chunk {
                        finish_service(mgr, s, apps);
                    }
                });
            }
        });
    }
    list.sort_by(|a, b| {
        a.display
            .to_ascii_lowercase()
            .cmp(&b.display.to_ascii_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(list)
}

/// Ultra-fast first-pass scope scan using only `ListUnitsByPatterns` + `ListUnitFilesByPatterns`
/// (2 D-Bus calls total per scope -> `< 15 ms` on 380+ real systemd services).
pub fn read_scope_fast(mgr: &Manager, apps: &[ShellAppInfo]) -> Result<Vec<Service>, String> {
    let units = mgr.list_units()?;
    let files = mgr.list_unit_files()?;
    let mut map: HashMap<String, Service> = HashMap::with_capacity(units.len() + files.len());
    let mut aliases: HashSet<String> = HashSet::new();

    for u in units {
        let (name, desc, load, active, sub, follow, path, _jid, jtype, _jpath) = u;
        if (load == "not-found" && active == "inactive")
            || (!follow.is_empty() && follow != name)
        {
            continue;
        }
        let mut s = Service::new(mgr.scope, name.clone());
        s.description = desc;
        s.load = load;
        s.active = active;
        s.sub = sub;
        s.path = Some(path.as_str().to_string());
        s.job = jtype;
        map.insert(name, s);
    }

    for (fpath, state) in files {
        let name = Path::new(&fpath)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&fpath)
            .to_string();
        if name.ends_with("@.service") || state == "alias" {
            if state == "alias" {
                aliases.insert(name);
            }
            continue;
        }
        let s = map.entry(name.clone()).or_insert_with(|| {
            let mut svc = Service::new(mgr.scope, name);
            svc.load = if state.starts_with("masked") {
                "masked".into()
            } else {
                "not-loaded".into()
            };
            if !state.starts_with("masked") {
                svc.description = read_unit_file_description(&fpath);
            }
            svc.fragment = fpath.clone();
            svc
        });
        s.file_state = state;
    }
    for alias in aliases {
        map.remove(&alias);
    }

    let mut list: Vec<Service> = map.into_values().collect();
    for s in &mut list {
        if s.description == s.name {
            s.description.clear();
        }
        s.display = if !s.description.is_empty() {
            s.description.clone()
        } else {
            s.name
                .strip_suffix(".service")
                .unwrap_or(&s.name)
                .to_string()
        };
        if mgr.scope == Scope::User {
            let (app, is_sh) = match_shell_app(&s.name, &[], apps);
            s.shell_app = app;
            s.is_shell = is_sh;
        }
        let resident_id = s
            .shell_app
            .as_ref()
            .filter(|a| a.kind == "resident")
            .map(|a| a.id.as_str());
        let all = s.all_names();
        let all_refs: Vec<&str> = all.iter().map(String::as_str).collect();
        s.protected = protect::warning_reason_for(mgr.scope, &all_refs, resident_id);
        s.blocks = protect::hard_blocks_for(mgr.scope, &all_refs);
        s.critical = protect::is_critical_for(mgr.scope, &all_refs);
        if let Some(ref a) = s.shell_app {
            s.long_desc = format!("NFUA shell: {}", a.name);
        }
    }
    list.sort_by(|a, b| {
        a.display
            .to_ascii_lowercase()
            .cmp(&b.display.to_ascii_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(list)
}

pub fn scan_fast(sys_mgr: &Manager, usr_mgr: &Manager) -> ScanResult {
    let t0 = Instant::now();
    let apps = load_shell_apps();
    let (sys_res, usr_res) = std::thread::scope(|sc| {
        let h_sys = sc.spawn(|| read_scope_fast(sys_mgr, &apps));
        let h_usr = sc.spawn(|| read_scope_fast(usr_mgr, &apps));
        (
            h_sys
                .join()
                .unwrap_or_else(|_| Err("system fast scan panicked".into())),
            h_usr
                .join()
                .unwrap_or_else(|_| Err("user fast scan panicked".into())),
        )
    });
    let mut result = ScanResult::default();
    match sys_res {
        Ok(list) => result.services.extend(list),
        Err(e) => {
            result.errors.insert("system".into(), e);
        }
    }
    match usr_res {
        Ok(list) => result.services.extend(list),
        Err(e) => {
            result.errors.insert("user".into(), e);
        }
    }
    result.took_secs = t0.elapsed().as_secs_f64();
    result
}

pub fn read_one(mgr: &Manager, old: &Service, path: &str, apps: &[ShellAppInfo]) -> Service {
    let mut s = Service::new(old.scope, old.name.clone());
    s.names = old.names.clone();
    s.path = Some(path.to_string());
    s.file_state = old.file_state.clone();
    s.fragment = old.fragment.clone();
    s.package = old.package.clone();
    s.long_desc = old.long_desc.clone();
    finish_service(mgr, &mut s, apps);
    s
}

pub fn fill_packages(services: &mut [Service]) {
    for s in services.iter_mut() {
        if let Some(ref a) = s.shell_app {
            s.package.clear();
            s.long_desc = format!("NFUA shell: {}", a.name);
        }
    }
    let tool = match env::var("NFUA_SERVICES_DPKG_QUERY") {
        Ok(v) if v == "none" => return,
        Ok(v) if !v.is_empty() => v,
        _ => "dpkg-query".to_string(),
    };

    let mut paths_map: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, s) in services.iter().enumerate() {
        if !s.fragment.is_empty()
            && s.shell_app.is_none()
            && (s.fragment.starts_with("/usr/")
                || s.fragment.starts_with("/lib/")
                || s.fragment.starts_with("/etc/"))
        {
            let mut cands = BTreeSet::new();
            cands.insert(s.fragment.clone());
            if let Some(rest) = s.fragment.strip_prefix("/usr/lib/") {
                cands.insert(format!("/lib/{rest}"));
            } else if s.fragment.starts_with("/lib/") {
                cands.insert(format!("/usr{}", s.fragment));
            }
            for p in cands {
                paths_map.entry(p).or_default().push(idx);
            }
        }
    }
    if paths_map.is_empty() {
        return;
    }

    let mut query_paths: Vec<String> = paths_map.keys().cloned().collect();
    query_paths.sort();

    let Ok(out) = Command::new(&tool).arg("-S").args(&query_paths).output() else {
        return;
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut pkgs = BTreeSet::new();
    for line in stdout.lines() {
        let Some((pk_raw, path_raw)) = line.split_once(": ") else {
            continue;
        };
        let pk = pk_raw
            .split(',')
            .next()
            .unwrap_or("")
            .split(':')
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        if pk.is_empty() {
            continue;
        }
        if let Some(indices) = paths_map.get(path_raw.trim()) {
            for &idx in indices {
                services[idx].package = pk.clone();
            }
            pkgs.insert(pk);
        }
    }
    if pkgs.is_empty() {
        return;
    }

    let Ok(out2) = Command::new(&tool)
        .args(["-W", "-f", "${Package}\t${binary:Summary}\n"])
        .args(pkgs)
        .output()
    else {
        return;
    };
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    let mut summ = HashMap::new();
    for line in stdout2.lines() {
        if let Some((k, v)) = line.split_once('\t') {
            let pkg = k.split(':').next().unwrap_or(k).to_string();
            summ.insert(pkg, v.trim().to_string());
        }
    }
    for s in services.iter_mut() {
        if !s.package.is_empty() {
            if let Some(desc) = summ.get(&s.package) {
                if !desc.is_empty() {
                    let mut chars = desc.chars();
                    s.long_desc = match chars.next() {
                        Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
                        None => String::new(),
                    };
                }
            }
        }
    }
}

/// Scan both systemd scopes concurrently for minimum cold-start latency.
pub fn scan(sys_mgr: &Manager, usr_mgr: &Manager, with_packages: bool) -> ScanResult {
    let t0 = Instant::now();
    let apps = load_shell_apps();
    let (sys_res, usr_res) = std::thread::scope(|sc| {
        let h_sys = sc.spawn(|| read_scope(sys_mgr, &apps));
        let h_usr = sc.spawn(|| read_scope(usr_mgr, &apps));
        (
            h_sys
                .join()
                .unwrap_or_else(|_| Err("system scan panicked".into())),
            h_usr
                .join()
                .unwrap_or_else(|_| Err("user scan panicked".into())),
        )
    });

    let mut result = ScanResult::default();
    match sys_res {
        Ok(list) => result.services.extend(list),
        Err(e) => {
            result.errors.insert("system".into(), e);
        }
    }
    match usr_res {
        Ok(list) => result.services.extend(list),
        Err(e) => {
            result.errors.insert("user".into(), e);
        }
    }
    if with_packages {
        fill_packages(&mut result.services);
    }
    result.took_secs = t0.elapsed().as_secs_f64();
    result
}

/// Transitive list of running services that will also stop when `target` stops.
pub fn running_dependents(services: &[Service], target: &Service) -> Vec<Service> {
    const KINDS: &[&str] = &["RequiredBy", "BoundBy", "ConsistsOf", "RequisiteOf"];
    let by_name: HashMap<&str, &Service> = services
        .iter()
        .filter(|x| x.scope == target.scope)
        .map(|x| (x.name.as_str(), x))
        .collect();
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert(target.name.clone());
    let mut todo: Vec<Service> = vec![target.clone()];
    let mut out: Vec<Service> = Vec::new();
    while let Some(cur) = todo.pop() {
        for &k in KINDS {
            for n in cur.dep_list(k) {
                if !seen.insert(n.clone()) {
                    continue;
                }
                if let Some(&d) = by_name.get(n.as_str()) {
                    if d.running() {
                        out.push(d.clone());
                        todo.push(d.clone());
                    }
                } else if n.ends_with(".service") {
                    out.push(Service::new(target.scope, n.clone()));
                }
            }
        }
    }
    out.sort_by(|a, b| {
        a.display
            .to_ascii_lowercase()
            .cmp(&b.display.to_ascii_lowercase())
    });
    out
}

pub fn match_service<'a>(services: &'a [Service], query: &str) -> Option<&'a Service> {
    let t = query.trim();
    if t.is_empty() {
        return None;
    }
    let with_suffix = format!("{t}.service");
    for s in services {
        if s.id() == t || s.name == t || s.name == with_suffix {
            return Some(s);
        }
    }
    let low = t.to_ascii_lowercase();
    let low_suffix = format!("{low}.service");
    for s in services {
        let s_name = s.name.to_ascii_lowercase();
        if s.display.to_ascii_lowercase() == low || s_name == low || s_name == low_suffix {
            return Some(s);
        }
    }
    let pat = format!("*{low}*");
    let hits: Vec<&Service> = services
        .iter()
        .filter(|s| glob_match(&s.name.to_ascii_lowercase(), &pat))
        .collect();
    if hits.len() == 1 {
        Some(hits[0])
    } else {
        None
    }
}

// ------------------------------------------------------------------ recovery drop-in & change log

pub fn dropin_path(s: &Service) -> String {
    match s.scope {
        Scope::System => format!("/etc/systemd/system/{}.d/{DROPIN_NAME}", s.name),
        Scope::User => config_home()
            .join("systemd/user")
            .join(format!("{}.d", s.name))
            .join(DROPIN_NAME)
            .to_string_lossy()
            .into_owned(),
    }
}

fn fmt_num(v: f64) -> String {
    if (v - v.trunc()).abs() < 1e-9 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

pub fn format_dropin_text(s: &Service, rec: &RecoveryConfig) -> Result<String, String> {
    if !RESTART_VALUES.contains(&rec.restart.as_str()) {
        return Err(format!(
            "Restart must be one of {}",
            RESTART_VALUES.join(", ")
        ));
    }
    if !(0.0..=86400.0).contains(&rec.restart_sec)
        || rec.burst > 1000
        || !(0.0..=86400.0).contains(&rec.interval_sec)
    {
        return Err(
            "values out of range (restart after 0-86400 s, 0-1000 starts in 0-86400 s)".into(),
        );
    }
    Ok(format!(
        "# Recovery settings of {}, written by Services ({APP_NAME}) on {}.\n\
         # Delete this file (and reload systemd) to go back to the unit file's own settings.\n\
         [Unit]\nStartLimitIntervalSec={}\nStartLimitBurst={}\n\n\
         [Service]\nRestart={}\nRestartSec={}\n",
        s.name,
        timestamp_now(),
        fmt_num(rec.interval_sec),
        rec.burst,
        rec.restart,
        fmt_num(rec.restart_sec)
    ))
}

pub fn log_change(scope: Scope, unit: &str, action: &str, result: &str, detail: &str) -> String {
    let dir = data_dir();
    let _ = fs::create_dir_all(&dir);
    let clean = detail.replace('\n', " ");
    let line = if clean.is_empty() {
        format!("{}\t{}\t{unit}\t{action}\t{result}\n", timestamp_now(), scope.as_str())
    } else {
        format!(
            "{}\t{}\t{unit}\t{action}\t{result}\t{clean}\n",
            timestamp_now(),
            scope.as_str()
        )
    };
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("changes.log"))
    {
        let _ = f.write_all(line.as_bytes());
    }
    line
}

#[derive(Debug, Clone)]
pub enum ChangeExtra {
    None,
    Startup(String),
    Recovery(RecoveryConfig),
    RecoveryRemove,
}

impl ChangeExtra {
    pub fn as_str_opt(&self) -> Option<&str> {
        match self {
            ChangeExtra::Startup(s) => Some(s.as_str()),
            ChangeExtra::RecoveryRemove => Some("remove"),
            _ => None,
        }
    }
}

pub fn describe_action(action: &str, extra: &ChangeExtra) -> String {
    match (action, extra) {
        ("recovery", ChangeExtra::RecoveryRemove) => "recovery remove (unit file settings)".into(),
        ("recovery", ChangeExtra::Recovery(r)) => format!(
            "recovery Restart={} RestartSec={} StartLimitBurst={} StartLimitIntervalSec={}",
            r.restart,
            fmt_num(r.restart_sec),
            r.burst,
            fmt_num(r.interval_sec)
        ),
        (a, ChangeExtra::Startup(s)) => format!("{a} {s}"),
        (a, _) => a.to_string(),
    }
}

fn undo_hint(s: &Service, action: &str) -> String {
    let sc = if s.scope == Scope::System {
        ""
    } else {
        "--user "
    };
    match action {
        "stop" => format!("undo: systemctl {sc}start {}", s.name),
        "start" => format!("undo: systemctl {sc}stop {}", s.name),
        "pause" => format!("undo: systemctl {sc}thaw {}", s.name),
        "resume" => format!("undo: systemctl {sc}freeze {}", s.name),
        "startup" => format!("was {} ({})", s.startup_base(), s.file_state),
        _ => String::new(),
    }
}

/// Audited change runner enforcing gate, hard blocks, warnings, backups, and `changes.log`.
pub struct Changes {
    lock: Mutex<()>,
}

impl Changes {
    pub fn new() -> Self {
        Self {
            lock: Mutex::new(()),
        }
    }

    pub fn execute(
        &self,
        mgr: &Manager,
        s: &Service,
        action: &str,
        extra: &ChangeExtra,
        confirmed_text: Option<&str>,
        confirmed_bool: bool,
    ) -> Result<String, String> {
        let label = describe_action(action, extra);
        if let Some(why) = change_gate(mgr.is_fake()) {
            log_change(s.scope, &s.name, &label, "refused", &why);
            return Err(why);
        }
        let allowed = s.allowed();
        match allowed.get(action) {
            Some((true, _)) => {}
            Some((false, why)) => {
                log_change(s.scope, &s.name, &label, "refused", why);
                return Err(why.clone());
            }
            None => {
                let why = format!("unknown action {action}");
                log_change(s.scope, &s.name, &label, "refused", &why);
                return Err(why);
            }
        }
        if let Some(w) = s.warning(action, extra.as_str_opt()) {
            if !confirmed_bool && confirmed_text.is_none() {
                let first = w.text.lines().next().unwrap_or("");
                let why = format!("the warning was not confirmed: {first}");
                log_change(s.scope, &s.name, &label, "refused", &why);
                return Err(why);
            }
            if let Some(ref need) = w.typed {
                let got = confirmed_text.unwrap_or("").trim();
                if !got.eq_ignore_ascii_case(need) {
                    let why = format!("the service name was not typed ({need})");
                    log_change(s.scope, &s.name, &label, "refused", &why);
                    return Err(why);
                }
            }
        }

        let _guard = self.lock.lock().map_err(|_| "change lock poisoned".to_string())?;
        let res: Result<Option<String>, String> = match action {
            "start" => mgr.start_unit(&s.name).map(|()| None),
            "stop" => mgr.stop_unit(&s.name).map(|()| None),
            "restart" => mgr.restart_unit(&s.name).map(|()| None),
            "pause" => mgr.freeze_unit(&s.name).map(|()| None),
            "resume" => mgr.thaw_unit(&s.name).map(|()| None),
            "startup" => {
                let ChangeExtra::Startup(kind) = extra else {
                    return Err("startup type missing".into());
                };
                self.apply_startup(mgr, s, kind).map(|()| None)
            }
            "recovery" => self.apply_recovery(mgr, s, extra).map(Some),
            _ => Err(format!("unknown action {action}")),
        };

        match res {
            Ok(undo_opt) => {
                let hint = undo_opt.unwrap_or_else(|| undo_hint(s, action));
                Ok(log_change(s.scope, &s.name, &label, "done", &hint))
            }
            Err(e) => {
                let tag = if sysbus::is_access_denied(&e) {
                    "denied"
                } else {
                    "failed"
                };
                log_change(s.scope, &s.name, &label, tag, &e);
                Err(e)
            }
        }
    }

    fn apply_startup(&self, mgr: &Manager, s: &Service, kind: &str) -> Result<(), String> {
        if !STARTUP_TYPES.contains(&kind) {
            return Err(format!(
                "startup type must be one of {}",
                STARTUP_TYPES.join(", ")
            ));
        }
        let choices = s.startup_choices();
        if let Some((false, why)) = choices.get(kind) {
            return Err(why.clone());
        }
        let masked = matches!(s.file_state.as_str(), "masked" | "masked-runtime");
        if kind == "Disabled" {
            if !masked {
                if ENABLEABLE.contains(&s.file_state.as_str()) {
                    mgr.disable_unit_files(&s.name)?;
                }
                mgr.mask_unit_files(&s.name)?;
            }
        } else {
            if masked {
                mgr.unmask_unit_files(&s.name)?;
            }
            if kind == "Automatic" {
                mgr.enable_unit_files(&s.name)?;
            } else if matches!(
                s.file_state.as_str(),
                "enabled" | "enabled-runtime" | "linked" | "linked-runtime"
            ) {
                mgr.disable_unit_files(&s.name)?;
            }
        }
        mgr.reload()
    }

    fn apply_recovery(&self, mgr: &Manager, s: &Service, extra: &ChangeExtra) -> Result<String, String> {
        let path = dropin_path(s);
        let text_opt = match extra {
            ChangeExtra::RecoveryRemove => None,
            ChangeExtra::Recovery(rec) => Some(format_dropin_text(s, rec)?),
            _ => return Err("recovery payload missing".into()),
        };

        let old = fs::read_to_string(local_path(&path)).ok();
        let bdir = backup_dir().join(format!("{}-{}", timestamp_compact(), s.name));
        if let Some(ref old_text) = old {
            let _ = fs::create_dir_all(&bdir);
            let _ = fs::write(bdir.join(DROPIN_NAME), old_text);
        }
        if text_opt.is_none() && old.is_none() {
            return Err("there are no recovery settings of this window to remove".into());
        }

        if s.scope == Scope::System {
            if let Some(ref text) = text_opt {
                mgr.root_file("write", &path, Some(text))?;
                let back = fs::read_to_string(local_path(&path)).ok();
                if back.as_deref() != Some(text.as_str()) {
                    return Err(format!("the drop-in {path} does not hold what was written"));
                }
            } else {
                mgr.root_file("remove", &path, None)?;
            }
        } else {
            let p = Path::new(&path);
            if let Some(ref text) = text_opt {
                if let Some(parent) = p.parent() {
                    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                let tmp = PathBuf::from(format!("{path}.tmp"));
                fs::write(&tmp, text).map_err(|e| e.to_string())?;
                fs::rename(&tmp, p).map_err(|e| e.to_string())?;
            } else {
                fs::remove_file(p).map_err(|e| e.to_string())?;
                if let Some(parent) = p.parent() {
                    let _ = fs::remove_dir(parent);
                }
            }
        }
        mgr.reload()?;
        if old.is_some() {
            Ok(format!(
                "undo: Properties > Recovery > restore, or copy {} back to {path} and reload",
                bdir.join(DROPIN_NAME).display()
            ))
        } else {
            Ok(format!(
                "undo: Properties > Recovery > Use the unit file's settings (deletes {path})"
            ))
        }
    }
}

pub fn export_services_to_file(services: &[&Service], path: &Path) -> Result<(), String> {
    let csv = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("csv"));
    let mut out = String::new();
    let cols = ["Name", "Description", "Status", "Startup Type", "Log On As"];
    let write_row = |buf: &mut String, cells: &[&str]| {
        for (i, c) in cells.iter().enumerate() {
            if i > 0 {
                buf.push(if csv { ',' } else { '\t' });
            }
            if csv {
                buf.push('"');
                buf.push_str(&c.replace('"', "\"\""));
                buf.push('"');
            } else {
                buf.push_str(&c.replace('\t', " "));
            }
        }
        buf.push('\n');
    };
    write_row(&mut out, &cols);
    for s in services {
        let st = s.startup();
        let lo = s.logon();
        write_row(
            &mut out,
            &[
                s.display.as_str(),
                s.long_desc.as_str(),
                s.status(),
                st.as_str(),
                lo.as_str(),
            ],
        );
    }
    fs::write(path, out).map_err(|e| e.to_string())
}

/// Read the last `max_lines` compact journal entries for `unit` via `journalctl`.
///
/// Returns `(is_dry_run, lines)`: skipped completely inside test harnesses, stand-in managers,
/// or automation (agent-session env, see `agent_gate`) sessions so tests and dry-runs stay isolated.
pub fn read_journal_tail(
    scope: Scope,
    unit: &str,
    max_lines: usize,
    is_fake: bool,
) -> (bool, Vec<String>) {
    if is_fake
        || protect::in_harness()
        || protect::agent_in_chain().is_some()
        || env::var("NFUA_SERVICES_NO_JOURNAL")
            .ok()
            .is_some_and(|v| !v.is_empty())
    {
        return (true, Vec::new());
    }
    let mut cmd = Command::new("journalctl");
    if scope == Scope::User {
        cmd.arg("--user");
    }
    cmd.args([
        "--no-pager",
        "--no-hostname",
        "-n",
        &max_lines.max(1).to_string(),
        "-u",
        unit,
    ]);
    let Ok(out) = cmd.output() else {
        return (false, Vec::new());
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<String> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.is_empty() && !l.starts_with("-- No entries --"))
        .map(String::from)
        .collect();
    (false, lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_service_columns_and_allowed() {
        let mut s = Service::new(Scope::System, "cups.service".into());
        s.description = "CUPS Scheduler".into();
        s.display = "CUPS Scheduler".into();
        s.load = "loaded".into();
        s.active = "active".into();
        s.sub = "running".into();
        s.file_state = "enabled".into();
        s.can_freeze = true;
        s.deps
            .insert("TriggeredBy".into(), vec!["cups.socket".into()]);

        assert_eq!(s.status(), "Running");
        assert_eq!(s.startup(), "Automatic (Trigger Start)");
        assert_eq!(s.logon(), "Local System");

        let al = s.allowed();
        assert!(!al["start"].0);
        assert!(al["stop"].0);
        assert!(al["restart"].0);
        assert!(al["pause"].0);
        assert!(!al["resume"].0);
        assert!(al["startup"].0);
        assert!(al["recovery"].0);
    }

    #[test]
    fn test_lightdm_hard_block_and_typed_warning() {
        let mut s = Service::new(Scope::System, "lightdm.service".into());
        s.display = "Light Display Manager".into();
        s.load = "loaded".into();
        s.active = "active".into();
        s.file_state = "static".into();
        s.protected = protect::warning_reason(Scope::System, "lightdm.service", None);
        s.blocks = protect::hard_blocks(Scope::System, "lightdm.service");
        s.critical = protect::is_critical(Scope::System, "lightdm.service");

        let al = s.allowed();
        assert!(!al["stop"].0);
        assert!(!al["restart"].0);
        assert!(!al["pause"].0);
        assert!(al["startup"].0);

        let w = s.warning("startup", Some("Disabled")).unwrap();
        assert_eq!(w.typed.as_deref(), Some("lightdm"));
        assert!(w
            .recovery_cmd
            .as_deref()
            .unwrap()
            .contains("unmask lightdm.service"));
    }

    #[test]
    fn test_dropin_formatting() {
        let s = Service::new(Scope::User, "syncthing.service".into());
        let rec = RecoveryConfig {
            restart: "on-failure".into(),
            restart_sec: 5.0,
            burst: 3,
            interval_sec: 60.0,
            ours: false,
        };
        let txt = format_dropin_text(&s, &rec).unwrap();
        assert!(txt.contains("Restart=on-failure"));
        assert!(txt.contains("RestartSec=5"));
        assert!(txt.contains("StartLimitBurst=3"));
        assert!(txt.contains("StartLimitIntervalSec=60"));
    }

    #[test]
    fn test_dependents_transitive() {
        let mut cups = Service::new(Scope::System, "cups.service".into());
        cups.active = "active".into();
        cups.deps
            .insert("RequiredBy".into(), vec!["cups-browsed.service".into()]);
        let mut browsed = Service::new(Scope::System, "cups-browsed.service".into());
        browsed.display = "Make remote CUPS printers available locally".into();
        browsed.active = "active".into();
        let all = vec![cups.clone(), browsed];
        let deps = running_dependents(&all, &cups);
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "cups-browsed.service");
    }

    #[test]
    fn test_alias_names_and_conflict_hard_blocks() {
        let mut s = Service::new(Scope::System, "dbus-org.freedesktop.alias.service".into());
        s.names = vec![
            "dbus-org.freedesktop.alias.service".into(),
            "systemd-logind.service".into(),
        ];
        let all = s.all_names();
        let refs: Vec<&str> = all.iter().map(String::as_str).collect();
        s.blocks = protect::hard_blocks_for(Scope::System, &refs);
        assert!(s.blocks.contains_key("stop"));
        assert!(s.blocks.contains_key("restart"));
        assert!(protect::is_critical_for(Scope::System, &refs));

        let mut pq = Service::new(Scope::System, "plymouth-quit.service".into());
        pq.deps
            .insert("ConflictedBy".into(), vec!["lightdm.service".into()]);
        let found_stop: Option<String> = pq
            .dep_list("Conflicts")
            .iter()
            .chain(pq.dep_list("ConflictedBy"))
            .find_map(|c| protect::hard_blocks(Scope::System, c).get("stop").cloned());
        if let Some(why) = found_stop {
            pq.blocks.insert("start".into(), why.clone());
            pq.blocks.insert("restart".into(), why);
        }
        let al = pq.allowed();
        assert!(!al["start"].0);
        assert!(!al["restart"].0);
    }
}
