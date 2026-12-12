//! Scheduled jobs model, readers, journal history/overview, and guarded mutations
//! (1:1 parity with `model.py`).
//!
//! Safety guarantees:
//! - Strictly fail-closed `agent_in_chain()` refuses every mutation when this process
//!   or any ancestor carries an agent-session environment variable (unless stand-in tools via
//!   `NFUA_TASKSCHED_BIN` are active and `NFUA_TASKSCHED_READONLY` is unset).
//! - When `NFUA_TASKSCHED_BIN` is set, ONLY stand-in tools in that directory are invoked.
//! - Every change creates a private backup (`0700`/`0600`) and appends an undo hint to
//!   `~/.local/share/nfua/tasksched/changes.log`.

use crate::sched;
use crate::units::{self, ActionSpec, TaskSettings, TaskSpec};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const FOLDERS: [&str; 6] = [
    "",
    "NFUA shell",
    "User timers",
    "System timers",
    "Cron",
    "At log on",
];

pub const MSG_START: &str = "7d4958e842da4a758f6c1cdc7b36dcc5";
pub const MSG_DONE: &str = "39f53479d3a045ac8e11786248231fbf";
pub const MSG_FAILED: &str = "be02cf6855d2428ba40df7e9d022f03d";
pub const MSG_EXIT: &str = "98e322203f7a4ed290d09fe03c09fe15";
pub const MSG_RESULT: &str = "d9b373ed55a64feb8242e02dbe79a49c";
pub const MSG_SUCCESS: &str = "7ad2d189f7e94e70a38c781354912448";

pub const HRESULT_OK: &str = "The operation completed successfully. (0x0)";
pub const HRESULT_RUNNING: &str = "The task is currently running. (0x41301)";
pub const HRESULT_NEVER: &str = "The task has not yet run. (0x41303)";

pub const DROPIN: &str = "90-nfua-tasksched.conf";
pub const DISABLED_TAG: &str = "#nfua-task-disabled# ";

pub const TIMER_KEYS: [&str; 6] = [
    "OnCalendar",
    "OnBootSec",
    "OnStartupSec",
    "OnActiveSec",
    "OnUnitActiveSec",
    "OnUnitInactiveSec",
];

pub const CRON_WORDS: [&str; 8] = [
    "@reboot",
    "@yearly",
    "@annually",
    "@monthly",
    "@weekly",
    "@daily",
    "@midnight",
    "@hourly",
];

const TIMER_PROPS: &str = "Id,Description,UnitFileState,ActiveState,LoadState,FragmentPath,DropInPaths,Unit,NextElapseUSecRealtime,LastTriggerUSec";
const SERVICE_PROPS: &str = "Id,Description,ActiveState,SubState,Result,ExecMainStatus,ExecMainCode,ExecMainStartTimestamp,ExecMainExitTimestamp,FragmentPath,DropInPaths,LoadState";

const ROOT_SCRIPT: &str = r#"set -eu
op=$1; path=$2; dir=$(dirname -- "$path"); tmp=""
trap 'rm -f -- "$tmp"' EXIT
case "$op" in
write) mkdir -p -- "$dir"; tmp=$(mktemp -- "$dir/.nfua.XXXXXX"); printf '%s' "$3" | base64 -d > "$tmp"
       chmod 0644 -- "$tmp"; mv -f -- "$tmp" "$path";;
remove) rm -f -- "$path"
        case "$dir" in /etc/systemd/system/*.d) rmdir -- "$dir" 2>/dev/null || true;; esac;;
*) exit 2;;
esac"#;

// ---------------------------------------------------------------------------
// Path helpers
// ---------------------------------------------------------------------------

pub fn home_dir() -> PathBuf {
    if let Ok(h) = env::var("HOME") {
        if !h.is_empty() {
            return PathBuf::from(h);
        }
    }
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() && !(*pw).pw_dir.is_null() {
            if let Ok(s) = std::ffi::CStr::from_ptr((*pw).pw_dir).to_str() {
                return PathBuf::from(s);
            }
        }
    }
    PathBuf::from("/")
}

pub fn config_home() -> PathBuf {
    env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"))
}

pub fn data_home() -> PathBuf {
    env::var("XDG_DATA_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".local").join("share"))
}

fn dbus_is_real_bus_str(addr: Option<&str>) -> bool {
    let Some(raw) = addr else {
        return true;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return true;
    }
    trimmed.contains("/run/user/")
        || trimmed.contains("/run/dbus/")
        || trimmed.contains("/var/run/dbus/")
}

fn harness_allowed_with(is_cfg_test: bool, harness_env: bool, automation: bool, dbus_addr: Option<&str>) -> bool {
    if is_cfg_test {
        return true;
    }
    if !harness_env {
        return false;
    }
    if automation && dbus_is_real_bus_str(dbus_addr) {
        return false;
    }
    true
}

pub fn test_harness_active() -> bool {
    let harness_env = nfua_common_rs::paths::in_test()
        || env::var("NFUA_COMMON_RESTART_TEST")
            .ok()
            .is_some_and(|v| !v.is_empty());
    let automation =
        nfua_common_rs::paths::in_automation() || agent_in_chain(None, Path::new("/proc")).is_some();
    let dbus_addr = env::var("DBUS_SESSION_BUS_ADDRESS").ok();
    harness_allowed_with(cfg!(test), harness_env, automation, dbus_addr.as_deref())
}

pub fn test_env_var(name: &str) -> Option<String> {
    if !test_harness_active() {
        return None;
    }
    env::var(name).ok().filter(|s| !s.is_empty())
}

pub fn unit_dir() -> PathBuf {
    test_env_var("NFUA_TASKSCHED_UNIT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| config_home().join("systemd").join("user"))
}

pub fn app_data() -> PathBuf {
    data_home().join("nfua").join(units::FILES)
}

pub fn log_path() -> PathBuf {
    app_data().join("changes.log")
}

pub fn settings_path() -> PathBuf {
    config_home()
        .join("nfua")
        .join(units::FILES)
        .join("settings.json")
}

pub fn state_path() -> PathBuf {
    config_home()
        .join("nfua")
        .join(units::FILES)
        .join("state.json")
}

pub fn etc_root() -> PathBuf {
    test_env_var("NFUA_TASKSCHED_ETC")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc"))
}

pub fn local_path(path: &str) -> PathBuf {
    let root = etc_root();
    if let Some(rest) = path.strip_prefix("/etc/") {
        if root != Path::new("/etc") {
            return root.join(rest);
        }
    }
    PathBuf::from(path)
}

pub fn etc_path(local: &str) -> String {
    let root_s = etc_root().to_string_lossy().trim_end_matches('/').to_string();
    if root_s != "/etc" {
        let prefix = format!("{root_s}/");
        if let Some(rest) = local.strip_prefix(&prefix) {
            return format!("/etc/{rest}");
        }
    }
    local.to_string()
}

pub fn autostart_dirs() -> (PathBuf, Vec<PathBuf>) {
    let user = config_home().join("autostart");
    let raw = env::var("XDG_CONFIG_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/etc/xdg".to_string());
    let sysdirs = raw
        .split(':')
        .filter(|p| !p.is_empty())
        .map(|p| PathBuf::from(p).join("autostart"))
        .collect();
    (user, sysdirs)
}

// ---------------------------------------------------------------------------
// Strict fail-closed agent session gate (1:1 with model.agent_in_chain)
// ---------------------------------------------------------------------------

fn is_agent_env_pair(key: &[u8], val: &[u8]) -> bool {
    if val.is_empty() {
        return false;
    }
    if key == b"NFUA_AUTOMATION" && val != b"0" {
        return true;
    }
    // Agent-session, vendor-credential and tool-family prefixes (hashed, see `agent_gate`).
    nfua_common_rs::agent_gate::is_secret_env_key(key)
        || nfua_common_rs::agent_gate::is_family_env_key(key)
        || nfua_common_rs::agent_gate::is_agent_env_pair(key, val)
}

fn env_has_agent_key(bytes: &[u8]) -> bool {
    for entry in bytes.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let (key, val) = match entry.iter().position(|&b| b == b'=') {
            Some(eq) => (&entry[..eq], &entry[eq + 1..]),
            None => (entry, &b""[..]),
        };
        if is_agent_env_pair(key, val) {
            return true;
        }
    }
    false
}

/// True iff `base` (`/proc/<pid>`) is the user's own `systemd --user` manager
/// (`ppid == 1`, `comm == systemd`, `cmdline == [/usr]/lib/systemd/systemd --user`).
/// PAM spawns `systemd --user` as root then drops UID (`PR_SET_DUMPABLE=0`), so its
/// `/proc/<pid>/environ` is `EACCES` for non-root children; stopping the walk cleanly
/// here prevents false-positive read-only lockouts for desktop-launched apps.
fn is_user_systemd(base: &Path) -> bool {
    let Ok(stat) = fs::read_to_string(base.join("stat")) else {
        return false;
    };
    let Some((comm_part, after)) = stat.rsplit_once(')') else {
        return false;
    };
    let comm = comm_part
        .split_once('(')
        .map(|(_, c)| c)
        .unwrap_or("");
    let ppid = after
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(0);
    if ppid != 1 || comm != "systemd" {
        return false;
    }
    let Ok(cmd) = fs::read(base.join("cmdline")) else {
        return false;
    };
    let args: Vec<&[u8]> = cmd.split(|&b| b == 0).collect();
    args.len() >= 2
        && (args[0] == b"/usr/lib/systemd/systemd" || args[0] == b"/lib/systemd/systemd")
        && args[1] == b"--user"
}

/// Returns `Some("pid (name)")` if this process or any ancestor carries an automation marker,
/// failing closed on invalid pid/ppid, loops, deep chains (>128), unreadable stat, or unreadable
/// own-uid environ (stopping cleanly at verified `systemd --user`).
pub fn agent_in_chain(start_pid: Option<i32>, proc_root: &Path) -> Option<String> {
    if start_pid.is_none()
        && (nfua_common_rs::paths::in_automation()
            || env::vars_os().any(|(k, v)| {
                is_agent_env_pair(
                    k.to_string_lossy().as_bytes(),
                    v.to_string_lossy().as_bytes(),
                )
            }))
    {
        return Some(format!("{} (this process)", std::process::id()));
    }
    let mut pid = start_pid.unwrap_or_else(|| unsafe { libc::getppid() });
    if pid <= 0 {
        return Some(format!("{pid} (unverified)"));
    }
    let uid = unsafe { libc::geteuid() };
    let mut seen = HashSet::new();
    while pid > 1 {
        if !seen.insert(pid) || seen.len() > 128 {
            return Some(format!("{pid} (unverified)"));
        }
        let base = proc_root.join(pid.to_string());
        match fs::read(base.join("environ")) {
            Ok(data) => {
                if env_has_agent_key(&data) {
                    let cname = fs::read_to_string(base.join("comm"))
                        .map(|s| s.trim().to_string())
                        .unwrap_or_else(|_| "?".to_string());
                    return Some(format!("{pid} ({cname})"));
                }
            }
            Err(_) => {
                if uid == 0 {
                    return Some(format!("{pid} (unreadable)"));
                }
                if is_user_systemd(&base) {
                    return None;
                }
                match fs::metadata(&base) {
                    Ok(meta) if meta.uid() == uid => {
                        return Some(format!("{pid} (unreadable)"));
                    }
                    Err(_) => {
                        return Some(format!("{pid} (unreadable)"));
                    }
                    _ => {}
                }
            }
        }
        let stat_str = match fs::read_to_string(base.join("stat")) {
            Ok(s) => s,
            Err(_) => return Some(format!("{pid} (unverified)")),
        };
        let Some((_, after_comm)) = stat_str.rsplit_once(')') else {
            return Some(format!("{pid} (unverified)"));
        };
        let ppid = after_comm
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(-1);
        if ppid <= 0 {
            return Some(format!("{pid} (unverified)"));
        }
        pid = ppid;
    }
    None
}

// ---------------------------------------------------------------------------
// Command runner (`Tools`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Tools {
    pub bin: String,
}

impl Default for Tools {
    fn default() -> Self {
        Self::new()
    }
}

impl Tools {
    pub fn new() -> Self {
        Self {
            bin: test_env_var("NFUA_TASKSCHED_BIN").unwrap_or_default(),
        }
    }

    pub fn has_standins(&self) -> bool {
        !self.bin.is_empty()
    }

    pub fn resolve(&self, name: &str) -> Result<PathBuf, String> {
        if !self.bin.is_empty() {
            let p = PathBuf::from(&self.bin).join(name);
            if p.is_file() {
                if let Ok(meta) = fs::metadata(&p) {
                    if meta.permissions().mode() & 0o111 != 0 {
                        return Ok(p);
                    }
                }
            }
            return Err(format!("stand-in {name} missing in {}", self.bin));
        }
        Ok(units::find_in_path(name).unwrap_or_else(|| PathBuf::from(format!("/usr/bin/{name}"))))
    }

    pub fn has_tool(&self, name: &str) -> bool {
        if !self.bin.is_empty() {
            let p = PathBuf::from(&self.bin).join(name);
            p.is_file()
                && fs::metadata(&p)
                    .map(|m| m.permissions().mode() & 0o111 != 0)
                    .unwrap_or(false)
        } else {
            units::find_in_path(name).is_some()
        }
    }

    pub fn run(&self, argv: &[&str], timeout_secs: u64) -> (i32, String, String) {
        if argv.is_empty() {
            return (127, String::new(), "empty argv".to_string());
        }
        let exe = match self.resolve(argv[0]) {
            Ok(p) => p,
            Err(e) => return (127, String::new(), e),
        };
        let mut child = match Command::new(&exe)
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("SYSTEMD_PAGER", "")
            .env("SYSTEMD_COLORS", "0")
            .env("LC_ALL", "C.UTF-8")
            .spawn()
        {
            Ok(c) => c,
            Err(e) => return (127, String::new(), e.to_string()),
        };

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let out_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = stdout_pipe {
                use std::io::Read;
                let _ = r.read_to_end(&mut buf);
            }
            buf
        });
        let err_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = stderr_pipe {
                use std::io::Read;
                let _ = r.read_to_end(&mut buf);
            }
            buf
        });

        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let out_bytes = out_thread.join().unwrap_or_default();
                    let err_bytes = err_thread.join().unwrap_or_default();
                    return (
                        status.code().unwrap_or(1),
                        String::from_utf8_lossy(&out_bytes).into_owned(),
                        String::from_utf8_lossy(&err_bytes).into_owned(),
                    );
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = out_thread.join();
                        let _ = err_thread.join();
                        return (127, String::new(), format!("timed out after {timeout_secs}s"));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_thread.join();
                    let _ = err_thread.join();
                    return (127, String::new(), e.to_string());
                }
            }
        }
    }

    pub fn systemctl(&self, scope: &str, args: &[&str], timeout_secs: u64) -> (i32, String, String) {
        let mut argv = vec!["systemctl"];
        if scope == "user" {
            argv.push("--user");
        }
        argv.extend_from_slice(args);
        self.run(&argv, timeout_secs)
    }

    pub fn journal(&self, scope: &str, args: &[&str], timeout_secs: u64) -> (i32, String, String) {
        let mut argv = vec!["journalctl"];
        if scope == "user" {
            argv.push("--user");
        }
        argv.extend_from_slice(&["--no-pager", "-o", "json"]);
        argv.extend_from_slice(args);
        self.run(&argv, timeout_secs)
    }

    pub fn guard(&self) -> Result<(), String> {
        if env::var("NFUA_TASKSCHED_READONLY")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
        {
            return Err(
                "read-only run ($NFUA_TASKSCHED_READONLY): nothing is changed".to_string(),
            );
        }
        if env::var_os("NFUA_COMMON_RESTART_TEST").is_some() && self.bin.is_empty() {
            return Err("test run without the stand-in tools: nothing is changed".to_string());
        }
        if self.bin.is_empty() {
            if let Some(who) = agent_in_chain(None, Path::new("/proc")) {
                return Err(format!(
                    "started from an automated session (process {who}): Task Scheduler \
                     only shows tasks there; start it from the desktop to change one"
                ));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Parsing helpers & Task structures
// ---------------------------------------------------------------------------

pub fn parse_show(text: &str) -> Vec<HashMap<String, String>> {
    let mut out = Vec::new();
    let mut cur = HashMap::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            cur.insert(k.to_string(), v.to_string());
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub fn unix_ts(v: Option<&str>) -> Option<f64> {
    let s = v?.trim();
    let rest = s.strip_prefix('@')?;
    let t: f64 = rest.parse().ok()?;
    if t > 0.0 { Some(t) } else { None }
}

pub fn usec(v: Option<&Value>) -> Option<f64> {
    let val = v?;
    let n = match val {
        Value::Number(num) => num.as_i64()?,
        Value::String(s) => s.trim().parse::<i64>().ok()?,
        _ => return None,
    };
    if n > 0 { Some(n as f64 / 1e6) } else { None }
}

pub fn result_text(code: Option<i32>, result: Option<&str>) -> String {
    let res = result.unwrap_or("");
    if code.is_none() && res.is_empty() {
        return String::new();
    }
    if matches!(res, "" | "success" | "done") && matches!(code, None | Some(0)) {
        return HRESULT_OK.to_string();
    }
    if res == "timeout" {
        return "The task was terminated: it ran longer than allowed. (0x41306)".to_string();
    }
    if matches!(res, "signal" | "core-dump" | "watchdog") {
        let extra = code.map(|c| format!(" {c}")).unwrap_or_default();
        return format!("The task was ended by a signal{extra}. (0x41306)");
    }
    if res == "start-limit-hit" {
        return "The task was started too often. (0x800710E0)".to_string();
    }
    if matches!(res, "resources" | "exec-condition" | "condition") {
        return format!("The task's conditions were not met ({res}). (0x8004131F)");
    }
    if let Some(c) = code {
        if c != 0 {
            return format!("Exit code {c}. (0x{c:x})");
        }
    }
    format!(
        "Failed ({}). (0x1)",
        if res.is_empty() { "error" } else { res }
    )
}

#[derive(Debug, Clone)]
pub struct CronMeta {
    pub etc: String,
    pub line: usize,
    pub text: String,
    pub system: bool,
    pub schedule: String,
    pub user: Option<String>,
    pub command: String,
}

#[derive(Debug, Clone)]
pub struct Task {
    pub id: String,
    pub name: String,
    pub folder: String,
    pub kind: String,  // "timer" | "cron" | "logon"
    pub scope: String, // "user" | "system"
    pub status: String, // "Ready" | "Running" | "Disabled"
    pub enabled: bool,
    pub running: bool,
    pub triggers: Vec<(String, String)>,
    pub next_run: Option<f64>,
    pub last_run: Option<f64>,
    pub last_code: Option<i32>,
    pub last_result: String,
    pub author: String,
    pub created: Option<f64>,
    pub description: String,
    pub actions: Vec<ActionSpec>,
    pub settings: TaskSettings,
    pub has_settings: bool,
    pub owned: bool,
    pub spec: Option<TaskSpec>,
    pub unit: String,
    pub service: String,
    pub paths: Vec<String>,
    pub raw: String,
    pub ops: BTreeSet<String>,
    pub note: String,
    pub admin: bool,
    pub fragment: String,
    pub cron: Option<CronMeta>,
    pub exec_count: usize,
}

impl Task {
    pub fn location(&self) -> String {
        if self.folder.is_empty() {
            "\\".to_string()
        } else {
            format!("\\{}", self.folder)
        }
    }

    pub fn trigger_text(&self) -> String {
        sched::triggers_summary(&self.triggers)
    }

    pub fn has_op(&self, op: &str) -> bool {
        self.ops.contains(op)
    }

    pub fn as_json(&self) -> Value {
        let trigs: Vec<Value> = self
            .triggers
            .iter()
            .map(|(t, r)| json!({ "text": t, "raw": r }))
            .collect();
        let settings_val = if self.has_settings {
            json!({
                "persistent": self.settings.persistent,
                "random_delay": self.settings.random_delay,
                "timeout": if self.settings.timeout > 0.0 { json!(self.settings.timeout) } else { Value::Null },
                "ac_power": self.settings.ac_power,
            })
        } else {
            json!({})
        };
        json!({
            "id": self.id,
            "name": self.name,
            "folder": if self.folder.is_empty() { "Task Scheduler Library" } else { &self.folder },
            "location": self.location(),
            "kind": self.kind,
            "scope": self.scope,
            "status": self.status,
            "enabled": self.enabled,
            "running": self.running,
            "triggers": trigs,
            "next_run": self.next_run,
            "last_run": self.last_run,
            "last_result_code": self.last_code,
            "last_result": self.last_result,
            "author": self.author,
            "created": self.created,
            "description": self.description,
            "actions": self.actions,
            "settings": settings_val,
            "owned": self.owned,
            "unit": self.unit,
            "service": self.service,
            "paths": self.paths,
            "allowed": self.ops.iter().cloned().collect::<Vec<_>>(),
            "note": self.note,
        })
    }

    pub fn to_editable_spec(&self) -> TaskSpec {
        if let Some(ref s) = self.spec {
            let mut copy = s.clone();
            copy.enabled = self.enabled;
            return copy;
        }
        TaskSpec {
            name: self.name.clone(),
            description: self.description.clone(),
            author: self.author.clone(),
            created: self.created,
            triggers: Vec::new(),
            actions: self.actions.clone(),
            settings: self.settings.clone(),
            enabled: self.enabled,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub tasks: Vec<Task>,
    pub errors: Vec<String>,
    pub at: f64,
}

impl Snapshot {
    pub fn by_folder(&self) -> BTreeMap<String, Vec<&Task>> {
        let mut out: BTreeMap<String, Vec<&Task>> = BTreeMap::new();
        for f in FOLDERS {
            out.insert(f.to_string(), Vec::new());
        }
        for t in &self.tasks {
            out.entry(t.folder.clone()).or_default().push(t);
        }
        for list in out.values_mut() {
            list.sort_by_key(|a| a.name.to_lowercase());
        }
        out
    }

    pub fn counts(&self) -> serde_json::Map<String, Value> {
        let bf = self.by_folder();
        let mut map = serde_json::Map::new();
        for f in FOLDERS {
            let key = if f.is_empty() {
                "Task Scheduler Library"
            } else {
                f
            };
            let n = bf.get(f).map(|v| v.len()).unwrap_or(0);
            map.insert(key.to_string(), json!(n));
        }
        map
    }

    pub fn get(&self, tid: &str) -> Option<&Task> {
        self.tasks.iter().find(|t| t.id == tid)
    }

    pub fn find_task(&self, query: &str) -> Option<&Task> {
        let q = query.trim();
        let low = q.to_lowercase();
        for t in &self.tasks {
            if t.id == q || t.unit == q || t.name.to_lowercase() == low {
                return Some(t);
            }
        }
        if !low.is_empty() {
            for t in &self.tasks {
                if t.name.to_lowercase().contains(&low) {
                    return Some(t);
                }
            }
        }
        None
    }

    pub fn next_wake(&self) -> Option<f64> {
        let now = sched::now_epoch();
        self.tasks
            .iter()
            .filter(|t| t.kind == "timer")
            .filter_map(|t| t.next_run)
            .filter(|&ts| ts > now)
            .fold(None, |acc: Option<f64>, x| {
                Some(match acc {
                    Some(a) => a.min(x),
                    None => x,
                })
            })
    }
}

/// The longest prefix of `s` that is at most `max` bytes and ends on a char boundary.
/// Byte-slicing (`&s[..s.len().min(n)]`) panics when byte `n` falls inside a
/// multi-byte character, e.g. a non-ASCII unit name or path quoted in an error.
pub fn clip_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub fn active_order<'a>(tasks: impl IntoIterator<Item = &'a Task>) -> Vec<&'a Task> {
    let mut v: Vec<&'a Task> = tasks.into_iter().collect();
    v.sort_by(|a, b| {
        let ka = (a.next_run.is_none(), a.next_run.unwrap_or(0.0));
        let kb = (b.next_run.is_none(), b.next_run.unwrap_or(0.0));
        ka.0.cmp(&kb.0)
            .then_with(|| ka.1.partial_cmp(&kb.1).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
    v
}

// ---------------------------------------------------------------------------
// Readers: timers, cron, autostart
// ---------------------------------------------------------------------------

fn read_text(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    fs::read_to_string(local_path(path)).unwrap_or_default()
}

fn file_mtime(path: &Path) -> Option<f64> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs_f64())
}

fn exec_actions(svc_sec: &units::UnitMap) -> Vec<ActionSpec> {
    let mut out = Vec::new();
    let Some(svc) = svc_sec.get("Service") else {
        return out;
    };
    let wd_raw = svc
        .get("WorkingDirectory")
        .and_then(|v| v.last())
        .map(String::as_str)
        .unwrap_or("");
    let wd = wd_raw.trim_start_matches(['-', '!']);
    let start_in = if matches!(wd, "" | "%h" | "~") {
        String::new()
    } else {
        wd.to_string()
    };
    if let Some(lines) = svc.get("ExecStart") {
        for raw_line in lines {
            let line = raw_line.trim_start_matches(['@', '-', ':', '+', '!']);
            let escaped = line.replace("$$", "\x00D").replace("%%", "\x00P");
            let words_raw = units::split_shell_words(&escaped)
                .unwrap_or_else(|_| escaped.split_whitespace().map(str::to_string).collect());
            let words: Vec<String> = words_raw
                .into_iter()
                .map(|w| w.replace("\x00D", "$").replace("\x00P", "%"))
                .collect();
            if words.is_empty() {
                continue;
            }
            let args = words[1..]
                .iter()
                .map(|w| units::shell_quote(w))
                .collect::<Vec<_>>()
                .join(" ");
            out.push(ActionSpec {
                program: words[0].clone(),
                arguments: args,
                start_in: start_in.clone(),
            });
        }
    }
    out
}

fn is_shell_job(actions: &[ActionSpec]) -> bool {
    for a in actions {
        let full = format!("{} {}\n", a.program, a.arguments);
        if full.contains("/.local/bin/nfua-")
            || full.contains("/nfua-shell")
            || full.contains("/nfua-tasksched")
            || full.contains("/nfua-common")
            || full.contains("/nfua-desktop")
            || full.contains("/nfua-taskbar")
            || full.contains("/nfua-search")
            || full.contains("/nfua-backup")
        {
            return true;
        }
    }
    false
}

fn package_owner(path: &str) -> String {
    if path.starts_with("/usr/lib/") || path.starts_with("/lib/") {
        "System (package)".to_string()
    } else if path.starts_with("/etc/") {
        "Administrator (/etc)".to_string()
    } else {
        "System".to_string()
    }
}

pub fn last_result_from_journal(
    tools: &Tools,
    scope: &str,
    service: &str,
    cache: &mut HashMap<(String, String), (Option<i32>, String)>,
) -> (Option<i32>, String) {
    let key = (scope.to_string(), service.to_string());
    if let Some(hit) = cache.get(&key) {
        return hit.clone();
    }
    let (rc, out, _) = tools.journal(
        scope,
        &[
            "-u",
            service,
            "-r",
            "-n",
            "60",
            "--output-fields=MESSAGE_ID,JOB_RESULT,EXIT_STATUS,EXIT_CODE,MESSAGE",
        ],
        10,
    );
    let mut code: Option<i32> = None;
    let mut res = String::new();
    let mut word = String::new();
    if rc == 0 {
        for line in out.lines() {
            let Ok(e) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let mid = e.get("MESSAGE_ID").and_then(Value::as_str).unwrap_or("");
            if (mid == MSG_DONE || mid == MSG_FAILED) && res.is_empty() {
                res = e
                    .get("JOB_RESULT")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        if mid == MSG_DONE {
                            "done".to_string()
                        } else {
                            "failed".to_string()
                        }
                    });
            } else if mid == MSG_RESULT && !res.is_empty() && word.is_empty() {
                if let Some(msg) = e.get("MESSAGE").and_then(Value::as_str) {
                    if let Some(pos) = msg.find("result '") {
                        let rest = &msg[pos + 8..];
                        if let Some(end) = rest.find('\'') {
                            word = rest[..end].to_string();
                        }
                    }
                }
            } else if mid == MSG_EXIT && !res.is_empty() && code.is_none() {
                code = e
                    .get("EXIT_STATUS")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<i32>().ok());
            } else if mid == MSG_START && !res.is_empty() {
                break;
            }
        }
    }
    if res == "done" && code.is_none() {
        code = Some(0);
    }
    if !word.is_empty() && word != "exit-code" {
        res = word;
    }
    let ans = (code, res);
    cache.insert(key, ans.clone());
    ans
}

pub fn read_timers(
    tools: &Tools,
    scope: &str,
    errors: &mut Vec<String>,
    journal_cache: &mut HashMap<(String, String), (Option<i32>, String)>,
) -> Vec<Task> {
    let (rc, out, err) = tools.systemctl(
        scope,
        &["list-unit-files", "--type=timer", "--no-pager", "-o", "json"],
        15,
    );
    if rc != 0 {
        let msg = if !err.trim().is_empty() {
            err.trim()
        } else {
            out.trim()
        };
        errors.push(format!("{scope} timers: {}", clip_bytes(msg, 200)));
        return Vec::new();
    }
    let files: Vec<Value> = serde_json::from_str(&out).unwrap_or_default();
    let mut names: Vec<String> = Vec::new();
    let mut states: HashMap<String, String> = HashMap::new();
    for f in &files {
        let uf = f.get("unit_file").and_then(Value::as_str).unwrap_or("");
        if !uf.contains('@') && uf.ends_with(".timer") {
            names.push(uf.to_string());
            states.insert(
                uf.to_string(),
                f.get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            );
        }
    }
    let ud = unit_dir();
    if scope == "user" {
        if let Ok(rd) = fs::read_dir(&ud) {
            let mut extra: Vec<String> = rd
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.ends_with(".timer") && !n.contains('@'))
                .collect();
            extra.sort();
            for n in extra {
                if let std::collections::hash_map::Entry::Vacant(e) = states.entry(n.clone()) {
                    names.push(n);
                    e.insert("not loaded".to_string());
                }
            }
        }
    }
    if names.is_empty() {
        return Vec::new();
    }

    let (rc, out, _) = tools.systemctl(
        scope,
        &["list-timers", "--all", "--no-pager", "-o", "json"],
        15,
    );
    let mut listed: HashMap<String, Value> = HashMap::new();
    if rc == 0 {
        if let Ok(arr) = serde_json::from_str::<Vec<Value>>(&out) {
            for item in arr {
                if let Some(u) = item.get("unit").and_then(Value::as_str) {
                    listed.insert(u.to_string(), item);
                }
            }
        }
    }

    let mut show_args: Vec<&str> = vec!["show", "--timestamp=unix", "-p", TIMER_PROPS, "--no-pager"];
    for n in &names {
        show_args.push(n.as_str());
    }
    let (rc, out, err) = tools.systemctl(scope, &show_args, 15);
    let mut shows: HashMap<String, HashMap<String, String>> = HashMap::new();
    if rc == 0 {
        for d in parse_show(&out) {
            if let Some(id) = d.get("Id").cloned() {
                shows.insert(id, d);
            }
        }
    } else {
        let msg = err.trim();
        errors.push(format!("{scope} timers show: {}", clip_bytes(msg, 200)));
    }

    let mut services: HashMap<String, String> = HashMap::new();
    let mut svc_set: BTreeSet<String> = BTreeSet::new();
    for n in &names {
        let svc = shows
            .get(n)
            .and_then(|d| d.get("Unit"))
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| format!("{}.service", n.trim_end_matches(".timer")));
        svc_set.insert(svc.clone());
        services.insert(n.clone(), svc);
    }
    let svc_names: Vec<String> = svc_set.into_iter().collect();
    let mut svc_args: Vec<&str> = vec!["show", "--timestamp=unix", "-p", SERVICE_PROPS, "--no-pager"];
    for s in &svc_names {
        svc_args.push(s.as_str());
    }
    let (rc, out, _) = tools.systemctl(scope, &svc_args, 15);
    let mut svc_show: HashMap<String, HashMap<String, String>> = HashMap::new();
    if rc == 0 {
        for d in parse_show(&out) {
            if let Some(id) = d.get("Id").cloned() {
                svc_show.insert(id, d);
            }
        }
    }

    let me = units::current_user_name();
    let mut tasks = Vec::new();
    for n in names {
        let d = shows.get(&n);
        let svc = services.get(&n).cloned().unwrap_or_default();
        let sd = svc_show.get(&svc);

        let tpath = d
            .and_then(|m| m.get("FragmentPath"))
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| {
                if scope == "user" {
                    ud.join(&n).to_string_lossy().into_owned()
                } else {
                    String::new()
                }
            });
        let spath = sd
            .and_then(|m| m.get("FragmentPath"))
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| {
                if scope == "user" {
                    ud.join(&svc).to_string_lossy().into_owned()
                } else {
                    String::new()
                }
            });

        let ttext = read_text(&tpath);
        let stext = read_text(&spath);
        let tdrop: Vec<String> = d
            .and_then(|m| m.get("DropInPaths"))
            .map(|s| s.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default();
        let sdrop: Vec<String> = sd
            .and_then(|m| m.get("DropInPaths"))
            .map(|s| s.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default();

        let tdrop_parsed: Vec<units::RawUnitMap> = tdrop
            .iter()
            .map(|p| units::parse_raw(&read_text(p), true))
            .collect();
        let sdrop_parsed: Vec<units::RawUnitMap> = sdrop
            .iter()
            .map(|p| units::parse_raw(&read_text(p), true))
            .collect();

        let tsec = units::merge_units(&units::parse_unit(&ttext), &tdrop_parsed);
        let ssec = units::merge_units(&units::parse_unit(&stext), &sdrop_parsed);
        let timer_sec = tsec.get("Timer").cloned().unwrap_or_default();
        let actions = exec_actions(&ssec);

        let tpath_p = Path::new(&tpath);
        let mut own = scope == "user"
            && units::is_own_file(tpath_p)
            && tpath_p.parent() == Some(ud.as_path());
        let spec = if own { units::read_spec(&ttext) } else { None };
        if own && spec.is_none() {
            own = false;
        }

        let name = spec
            .as_ref()
            .map(|sp| sp.name.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| n.trim_end_matches(".timer").to_string());
        let description = spec
            .as_ref()
            .map(|sp| sp.description.clone())
            .filter(|s| !s.is_empty())
            .or_else(|| d.and_then(|m| m.get("Description")).filter(|s| !s.is_empty()).cloned())
            .or_else(|| {
                tsec.get("Unit")
                    .and_then(|u| u.get("Description"))
                    .and_then(|v| v.last())
                    .cloned()
            })
            .unwrap_or_default();

        let state = d
            .and_then(|m| m.get("UnitFileState"))
            .filter(|s| !s.is_empty())
            .cloned()
            .or_else(|| states.get(&n).cloned())
            .unwrap_or_default();
        let active = d.and_then(|m| m.get("ActiveState")).map(String::as_str) == Some("active");
        let mut enabled = active
            || matches!(
                state.as_str(),
                "enabled" | "enabled-runtime" | "linked" | "linked-runtime"
            );
        let mut note = String::new();
        if state == "not loaded" {
            note = "The unit files exist but the user manager has not read them yet.".to_string();
            enabled = false;
        }

        let rd = timer_sec
            .get("RandomizedDelaySec")
            .and_then(|v| v.last())
            .and_then(|s| sched::parse_span(s))
            .unwrap_or(0.0);
        let to_raw = ssec
            .get("Service")
            .and_then(|s| s.get("TimeoutStartSec"))
            .and_then(|v| v.last())
            .map(String::as_str)
            .unwrap_or("");
        let timeout = if to_raw.is_empty() || to_raw == "infinity" {
            0.0
        } else {
            sched::parse_span(to_raw).unwrap_or(0.0)
        };
        let persistent = timer_sec
            .get("Persistent")
            .and_then(|v| v.last())
            .map(|s| matches!(s.to_ascii_lowercase().as_str(), "true" | "yes" | "1" | "on"))
            .unwrap_or(false);
        let ac_power = ssec
            .get("Unit")
            .and_then(|u| u.get("ConditionACPower"))
            .and_then(|v| v.last())
            .map(|s| matches!(s.to_ascii_lowercase().as_str(), "true" | "yes" | "1"))
            .unwrap_or(false);

        let lt = listed.get(&n);
        let next_run = if let Some(ltv) = lt {
            usec(ltv.get("next"))
        } else {
            unix_ts(d.and_then(|m| m.get("NextElapseUSecRealtime")).map(String::as_str))
        };
        let mut last_run = lt
            .and_then(|ltv| usec(ltv.get("last")))
            .or_else(|| unix_ts(d.and_then(|m| m.get("LastTriggerUSec")).map(String::as_str)));

        let sact = sd.and_then(|m| m.get("ActiveState")).map(String::as_str).unwrap_or("");
        let ssub = sd.and_then(|m| m.get("SubState")).map(String::as_str).unwrap_or("");
        let running = matches!(sact, "activating" | "active" | "deactivating" | "reloading")
            && !matches!(ssub, "exited" | "dead");
        let started = unix_ts(
            sd.and_then(|m| m.get("ExecMainStartTimestamp"))
                .map(String::as_str),
        );

        let status;
        let mut last_code = None;
        let mut last_result = String::new();
        if running {
            status = "Running".to_string();
            last_result = HRESULT_RUNNING.to_string();
            last_code = Some(0x41301);
            if let Some(st_ts) = started {
                last_run = Some(last_run.unwrap_or(0.0).max(st_ts));
            }
        } else {
            status = if enabled { "Ready" } else { "Disabled" }.to_string();
            if let Some(st_ts) = started {
                let code = sd
                    .and_then(|m| m.get("ExecMainStatus"))
                    .and_then(|s| s.parse::<i32>().ok())
                    .unwrap_or(0);
                last_code = Some(code);
                last_result = result_text(
                    Some(code),
                    sd.and_then(|m| m.get("Result")).map(String::as_str),
                );
                if last_run.is_none() {
                    last_run = Some(st_ts);
                }
            } else if last_run.is_some() {
                let (jcode, jres) = last_result_from_journal(tools, scope, &svc, journal_cache);
                if jcode.is_some() || !jres.is_empty() {
                    last_code = Some(jcode.unwrap_or(if matches!(jres.as_str(), "done" | "success") {
                        0
                    } else {
                        1
                    }));
                    last_result = result_text(jcode, Some(&jres));
                }
            } else {
                last_result = HRESULT_NEVER.to_string();
                last_code = Some(0x41303);
            }
        }

        let author = if own {
            spec.as_ref()
                .map(|sp| sp.author.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| me.clone())
        } else if scope == "user" {
            me.clone()
        } else {
            package_owner(&tpath)
        };
        let created = spec
            .as_ref()
            .and_then(|sp| sp.created)
            .or_else(|| file_mtime(&local_path(&tpath)));

        let dropin_suffix = format!("/{DROPIN}");
        let mut ours = Vec::new();
        for p in tdrop.iter().chain(sdrop.iter()) {
            if p.ends_with(&dropin_suffix) {
                ours.push(p.clone());
            }
        }
        let exec_count = ssec
            .get("Service")
            .and_then(|s| s.get("ExecStart"))
            .map(Vec::len)
            .unwrap_or(0);

        let mut ops: BTreeSet<String> = ["run", "end", "enable", "disable", "delete"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        if own {
            ops.insert("edit".to_string());
            ops.insert("export".to_string());
        } else {
            ops.insert("change".to_string());
            if !ours.is_empty() {
                ops.insert("revert".to_string());
            }
        }

        let folder;
        let admin;
        if scope == "user" {
            admin = false;
            if own {
                folder = if is_shell_job(&actions) {
                    "NFUA shell".to_string()
                } else {
                    String::new()
                };
            } else {
                folder = if is_shell_job(&actions) {
                    "NFUA shell".to_string()
                } else {
                    "User timers".to_string()
                };
            }
        } else {
            folder = "System timers".to_string();
            admin = true;
            if note.is_empty() {
                note = "System timer: every change asks for your password (polkit) and shows a warning first."
                    .to_string();
            }
        }

        let mut paths_all = Vec::new();
        for p in [&tpath, &spath] {
            if !p.is_empty() {
                paths_all.push(p.clone());
            }
        }
        paths_all.extend(tdrop);
        paths_all.extend(sdrop);

        tasks.push(Task {
            id: format!("{scope}:{n}"),
            name,
            folder,
            kind: "timer".to_string(),
            scope: scope.to_string(),
            status,
            enabled,
            running,
            triggers: sched::timer_triggers(&timer_sec, scope == "user"),
            next_run,
            last_run,
            last_code,
            last_result,
            author,
            created,
            description,
            actions,
            settings: TaskSettings {
                persistent,
                random_delay: rd,
                timeout,
                ac_power,
            },
            has_settings: true,
            owned: own,
            spec,
            unit: n,
            service: svc,
            paths: paths_all,
            raw: format!("# {tpath}\n{}\n# {spath}\n{}", ttext.trim_end(), stext.trim_end()),
            ops,
            note,
            admin,
            fragment: tpath,
            cron: None,
            exec_count,
        });
    }
    tasks
}

fn is_valid_etc_cron_file(real: &str) -> bool {
    if real == "/etc/crontab" {
        return true;
    }
    if let Some(rest) = real.strip_prefix("/etc/cron.d/") {
        return !rest.is_empty()
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    }
    false
}

fn cron_lines(text: &str, system: bool) -> Vec<(usize, String, Option<String>, String, bool)> {
    let mut out = Vec::new();
    let tag_trim = DISABLED_TAG.trim();
    for (idx, line) in text.lines().enumerate() {
        let mut s = line.trim();
        let mut enabled = true;
        if let Some(rest) = s.strip_prefix(tag_trim) {
            s = rest.trim();
            enabled = false;
        }
        if s.is_empty() || s.starts_with('#') {
            continue;
        }
        if let Some((lhs, _)) = s.split_once('=') {
            let k = lhs.trim();
            if !k.is_empty()
                && k.chars()
                    .next()
                    .map(|c| c.is_ascii_alphabetic() || c == '_')
                    .unwrap_or(false)
                && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                continue;
            }
        }
        let (sched_str, user, cmd) = if s.starts_with('@') {
            let need = if system { 3 } else { 2 };
            let parts = split_whitespace_n(s, need);
            if parts.len() < need {
                continue;
            }
            if system {
                (parts[0].to_string(), Some(parts[1].to_string()), parts[2].to_string())
            } else {
                (parts[0].to_string(), None, parts[1].to_string())
            }
        } else {
            let need = if system { 7 } else { 6 };
            let parts = split_whitespace_n(s, need);
            if parts.len() < need {
                continue;
            }
            let sp = parts[..5].join(" ");
            if system {
                (sp, Some(parts[5].to_string()), parts[6].to_string())
            } else {
                (sp, None, parts[5].to_string())
            }
        };
        out.push((idx + 1, sched_str, user, cmd, enabled));
    }
    out
}

fn split_whitespace_n(s: &str, n: usize) -> Vec<&str> {
    let mut out = Vec::with_capacity(n);
    let mut rest = s.trim_start();
    for i in 0..n {
        if rest.is_empty() {
            break;
        }
        if i + 1 == n {
            out.push(rest);
            break;
        }
        if let Some(pos) = rest.find(char::is_whitespace) {
            out.push(&rest[..pos]);
            rest = rest[pos..].trim_start();
        } else {
            out.push(rest);
            break;
        }
    }
    out
}

pub fn cron_name(cmd: &str) -> String {
    let mut paths: Vec<&str> = Vec::new();
    for tok in cmd.split_whitespace() {
        if tok.starts_with('/') && tok.len() > 1 {
            let clean = tok.trim_end_matches([';', '&', '|', ')']);
            if clean.starts_with('/') {
                paths.push(clean);
            }
        }
    }
    if cmd.contains("run-parts") {
        if let Some(last) = paths.last() {
            if let Some(base) = Path::new(last).file_name().and_then(|s| s.to_str()) {
                return base.to_string();
            }
        }
    }
    for p in &paths {
        let path = Path::new(p);
        if path.is_file() {
            if let Ok(meta) = fs::metadata(path) {
                if meta.permissions().mode() & 0o111 != 0 {
                    if let Some(base) = path.file_name().and_then(|s| s.to_str()) {
                        return base.to_string();
                    }
                }
            }
        }
    }
    if let Some(first) = cmd.split_whitespace().next() {
        Path::new(first)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(first)
            .to_string()
    } else {
        "command".to_string()
    }
}

fn cron_last_runs(tools: &Tools) -> HashMap<(String, String), f64> {
    let mut found = HashMap::new();
    let (rc, out, _) = tools.journal(
        "system",
        &["-u", "cron.service", "--since=-8d", "--output-fields=MESSAGE"],
        10,
    );
    if rc != 0 {
        return found;
    }
    for line in out.lines() {
        let Ok(e) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let msg = e.get("MESSAGE").and_then(Value::as_str).unwrap_or("");
        if let Some(rest) = msg.strip_prefix('(') {
            if let Some((user, after)) = rest.split_once(") CMD (") {
                if let Some(cmd) = after.strip_suffix(')') {
                    if let Some(t) = usec(e.get("__REALTIME_TIMESTAMP")) {
                        let key = (user.to_string(), cmd.trim().to_string());
                        let cur = found.get(&key).copied().unwrap_or(0.0);
                        if t > cur {
                            found.insert(key, t);
                        }
                    }
                }
            }
        }
    }
    found
}

pub fn read_cron(tools: &Tools, errors: &mut Vec<String>) -> Vec<Task> {
    let mut tasks = Vec::new();
    let me = units::current_user_name();
    let mut sources: Vec<(String, String, bool, String)> = Vec::new();

    if tools.has_tool("crontab") {
        let (rc, out, err) = tools.run(&["crontab", "-l"], 15);
        if rc == 0 {
            sources.push((format!("crontab of {me}"), out, false, "crontab -l".to_string()));
        } else if !err.to_ascii_lowercase().contains("no crontab") {
            let m = err.trim();
            errors.push(format!("crontab: {}", clip_bytes(m, 200)));
        }
    }

    let root = etc_root();
    let mut etc_files = vec![root.join("crontab")];
    if let Ok(rd) = fs::read_dir(root.join("cron.d")) {
        let mut extra: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        extra.sort();
        etc_files.extend(extra);
    }
    for p in etc_files {
        if !p.is_file() {
            continue;
        }
        let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if fname.starts_with('.')
            || fname.ends_with(".dpkg-old")
            || fname.ends_with(".dpkg-dist")
            || fname.ends_with('~')
        {
            continue;
        }
        let ps = p.to_string_lossy().into_owned();
        let text = fs::read_to_string(&p).unwrap_or_default();
        sources.push((ps.clone(), text, true, ps));
    }

    let last = cron_last_runs(tools);
    for (label, text, system, where_str) in sources {
        let lines: Vec<&str> = text.lines().collect();
        let real = if system { etc_path(&where_str) } else { String::new() };
        for (no, spec, user, cmd, enabled) in cron_lines(&text, system) {
            let base = cron_name(&cmd);
            let short_where = if system {
                Path::new(&where_str)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("cron")
            } else {
                "crontab"
            };
            let name = format!("{base} ({short_where}, line {no})");
            let next_run = if enabled {
                sched::cron_next(&spec, None).ok().flatten()
            } else {
                None
            };
            let eff_user = user.clone().unwrap_or_else(|| me.clone());
            let last_run = last.get(&(eff_user.clone(), cmd.trim().to_string())).copied();
            let raw_text = lines.get(no.saturating_sub(1)).copied().unwrap_or("").to_string();

            let mut ops = BTreeSet::new();
            let (admin, note) = if system && !is_valid_etc_cron_file(&real) {
                (
                    false,
                    "This cron file is shown read-only (its name is not one cron reads from /etc/cron.d)."
                        .to_string(),
                )
            } else {
                for op in ["enable", "disable", "delete", "change"] {
                    ops.insert(op.to_string());
                }
                let n = if system {
                    format!(
                        "A line of {real}: changes show a warning and ask for your password (polkit); the whole file is backed up first."
                    )
                } else {
                    "A line of your crontab: changes back up the crontab first (crontab FILE restores it)."
                        .to_string()
                };
                (system, n)
            };

            tasks.push(Task {
                id: format!("cron:{where_str}:{no}"),
                name,
                folder: "Cron".to_string(),
                kind: "cron".to_string(),
                scope: if system { "system" } else { "user" }.to_string(),
                status: if enabled { "Ready" } else { "Disabled" }.to_string(),
                enabled,
                running: false,
                triggers: vec![(sched::cron_text(&spec), spec.clone())],
                next_run,
                last_run,
                last_code: None,
                last_result: String::new(),
                author: eff_user,
                created: if system { file_mtime(Path::new(&where_str)) } else { None },
                description: format!("{label} line {no}: {cmd}"),
                actions: vec![ActionSpec {
                    program: "/bin/sh".to_string(),
                    arguments: format!("-c {}", units::shell_quote(&cmd)),
                    start_in: String::new(),
                }],
                settings: TaskSettings::default(),
                has_settings: false,
                owned: false,
                spec: None,
                unit: where_str.clone(),
                service: String::new(),
                paths: if system { vec![where_str.clone()] } else { Vec::new() },
                raw: format!(
                    "{spec} {}{cmd}",
                    user.as_deref().map(|u| format!("{u} ")).unwrap_or_default()
                ),
                ops,
                note,
                admin,
                fragment: String::new(),
                cron: Some(CronMeta {
                    etc: real.clone(),
                    line: no,
                    text: raw_text,
                    system,
                    schedule: spec,
                    user,
                    command: cmd,
                }),
                exec_count: 1,
            });
        }
    }
    tasks
}

fn parse_desktop_entry(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut in_entry = false;
    for line in text.lines() {
        let s = line.trim();
        if s.starts_with('[') {
            in_entry = s == "[Desktop Entry]";
            continue;
        }
        if in_entry && !s.starts_with('#') {
            if let Some((k, v)) = s.split_once('=') {
                map.entry(k.trim().to_string())
                    .or_insert_with(|| v.trim().to_string());
            }
        }
    }
    map
}

fn session_start(tools: &Tools) -> Option<f64> {
    if tools.has_standins() {
        return None;
    }
    let sid = env::var("XDG_SESSION_ID").ok().filter(|s| !s.is_empty())?;
    let (rc, out, _) = tools.run(
        &[
            "loginctl",
            "show-session",
            &sid,
            "-p",
            "Timestamp",
            "--timestamp=unix",
            "--value",
        ],
        3,
    );
    if rc == 0 {
        unix_ts(Some(out.trim()))
    } else {
        None
    }
}

fn strip_field_codes(exec: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = exec.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == ' '
            && i + 2 < chars.len()
            && chars[i + 1] == '%'
            && "fFuUdDnNickvm".contains(chars[i + 2])
        {
            i += 3;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

pub fn read_logon(tools: &Tools) -> Vec<Task> {
    let desktop = "XFCE";
    let (user_dir, sysdirs) = autostart_dirs();
    let mut seen: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut dirs = vec![user_dir.clone()];
    dirs.extend(sysdirs);
    for d in dirs {
        let Ok(rd) = fs::read_dir(&d) else {
            continue;
        };
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("desktop"))
            .collect();
        files.sort();
        for p in files {
            if let Some(n) = p.file_name().and_then(|s| s.to_str()) {
                seen.entry(n.to_string()).or_insert(p);
            }
        }
    }
    let logon = session_start(tools);
    let me = units::current_user_name();
    let mut tasks = Vec::new();
    for (n, p) in seen {
        let text = fs::read_to_string(&p).unwrap_or_default();
        let e = parse_desktop_entry(&text);
        if e.get("Type").map(String::as_str).unwrap_or("Application") != "Application" {
            continue;
        }
        let mut why = String::new();
        if e.get("Hidden")
            .map(|s| s.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
        {
            why = "Hidden=true".to_string();
        } else if e
            .get("X-GNOME-Autostart-enabled")
            .map(|s| s.eq_ignore_ascii_case("false"))
            .unwrap_or(false)
            || e.get("X-XFCE-Autostart-enabled")
                .map(|s| s.eq_ignore_ascii_case("false"))
                .unwrap_or(false)
        {
            why = "switched off".to_string();
        } else if let Some(only) = e.get("OnlyShowIn").filter(|s| !s.is_empty()) {
            if !only.split(';').any(|x| x == desktop) {
                why = format!("only for {}", only.trim_matches(';'));
            }
        } else if let Some(not_in) = e.get("NotShowIn") {
            if not_in.split(';').any(|x| x == desktop) {
                why = format!("not for {desktop}");
            }
        } else if let Some(try_exec) = e.get("TryExec").filter(|s| !s.is_empty()) {
            if units::find_in_path(try_exec).is_none() && !Path::new(try_exec).exists() {
                why = "program missing".to_string();
            }
        }

        let ps = p.to_string_lossy().into_owned();
        let is_user = p.starts_with(&user_dir);
        let enabled = why.is_empty();
        let exe = strip_field_codes(e.get("Exec").map(String::as_str).unwrap_or(""));
        let words = units::split_shell_words(&exe)
            .unwrap_or_else(|_| exe.split_whitespace().map(str::to_string).collect());
        let actions = if words.is_empty() {
            Vec::new()
        } else {
            vec![ActionSpec {
                program: words[0].clone(),
                arguments: words[1..]
                    .iter()
                    .map(|w| units::shell_quote(w))
                    .collect::<Vec<_>>()
                    .join(" "),
                start_in: e.get("Path").cloned().unwrap_or_default(),
            }]
        };
        let mut ops = BTreeSet::new();
        ops.insert("autoruns".to_string());

        tasks.push(Task {
            id: format!("logon:{n}"),
            name: e
                .get("Name")
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| n.trim_end_matches(".desktop").to_string()),
            folder: "At log on".to_string(),
            kind: "logon".to_string(),
            scope: if is_user { "user" } else { "system" }.to_string(),
            status: if enabled { "Ready" } else { "Disabled" }.to_string(),
            enabled,
            running: false,
            triggers: vec![(format!("At log on of {me}"), format!("XDG autostart: {ps}"))],
            next_run: None,
            last_run: if enabled { logon } else { None },
            last_code: None,
            last_result: String::new(),
            author: if is_user { me.clone() } else { "System".to_string() },
            created: file_mtime(&p),
            description: e.get("Comment").cloned().unwrap_or_default(),
            actions,
            settings: TaskSettings::default(),
            has_settings: false,
            owned: false,
            spec: None,
            unit: n,
            service: String::new(),
            paths: vec![ps],
            raw: text,
            ops,
            note: if why.is_empty() {
                String::new()
            } else {
                format!("Does not start at log on: {why}.")
            },
            admin: false,
            fragment: String::new(),
            cron: None,
            exec_count: 1,
        });
    }
    tasks
}

pub fn scan(tools: &Tools) -> Snapshot {
    let mut errors = Vec::new();
    let mut cache = HashMap::new();
    let mut tasks = Vec::new();
    tasks.extend(read_timers(tools, "user", &mut errors, &mut cache));
    tasks.extend(read_timers(tools, "system", &mut errors, &mut cache));
    tasks.extend(read_cron(tools, &mut errors));
    tasks.extend(read_logon(tools));
    Snapshot {
        tasks,
        errors,
        at: sched::now_epoch(),
    }
}

pub fn quick_counts(tools: &Tools) -> serde_json::Map<String, Value> {
    let mut counts = serde_json::Map::new();
    let mut own = 0_usize;
    let mut user = 0_usize;
    let mut sys = 0_usize;
    let ud = unit_dir();
    for scope in ["user", "system"] {
        let (rc, out, _) = tools.systemctl(
            scope,
            &["list-unit-files", "--type=timer", "--no-pager", "-o", "json"],
            10,
        );
        if rc == 0 {
            let arr: Vec<Value> = serde_json::from_str(&out).unwrap_or_default();
            let names: Vec<&str> = arr
                .iter()
                .filter_map(|v| v.get("unit_file").and_then(Value::as_str))
                .filter(|n| !n.contains('@'))
                .collect();
            if scope == "user" {
                for n in names {
                    if units::is_own_file(&ud.join(n)) {
                        own += 1;
                    } else {
                        user += 1;
                    }
                }
            } else {
                sys = names.len();
            }
        }
    }
    let mut errs = Vec::new();
    counts.insert("Task Scheduler Library".to_string(), json!(own));
    counts.insert("User timers".to_string(), json!(user));
    counts.insert("NFUA shell".to_string(), json!(0));
    counts.insert("System timers".to_string(), json!(sys));
    counts.insert("Cron".to_string(), json!(read_cron(tools, &mut errs).len()));
    counts.insert("At log on".to_string(), json!(read_logon(tools).len()));
    counts.insert(
        "note".to_string(),
        json!("quick count: shell jobs are counted under their own folder only by --list"),
    );
    counts
}

// ---------------------------------------------------------------------------
// Journal history & 24h Overview
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct HistoryRow {
    pub level: String,
    pub time: f64,
    pub event_id: u32,
    pub category: String,
    pub op: String,
    pub correlation: String,
    pub message: String,
}

fn json_message(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => {
            let bytes: Vec<u8> = arr
                .iter()
                .filter_map(|x| x.as_u64().map(|n| n as u8))
                .collect();
            String::from_utf8_lossy(&bytes).into_owned()
        }
        _ => String::new(),
    }
}

pub fn history(tools: &Tools, task: &Task, limit: usize) -> Option<Vec<HistoryRow>> {
    if task.kind != "timer" {
        return None;
    }
    let lim_s = limit.to_string();
    let (rc, out, err) = tools.journal(
        &task.scope,
        &["-u", &task.service, "-u", &task.unit, "-r", "-n", &lim_s],
        15,
    );
    if rc != 0 {
        let m = err.trim();
        return Some(vec![HistoryRow {
            level: "Warning".to_string(),
            time: sched::now_epoch(),
            event_id: 0,
            category: String::new(),
            op: String::new(),
            correlation: String::new(),
            message: format!("The journal could not be read: {}", clip_bytes(m, 200)),
        }]);
    }
    let mut rows = Vec::new();
    for line in out.lines() {
        let Ok(e) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let mid = e.get("MESSAGE_ID").and_then(Value::as_str).unwrap_or("");
        let msg = json_message(e.get("MESSAGE"));
        let t = usec(e.get("__REALTIME_TIMESTAMP")).unwrap_or(0.0);
        let inv = e
            .get("USER_INVOCATION_ID")
            .or_else(|| e.get("INVOCATION_ID"))
            .or_else(|| e.get("_SYSTEMD_INVOCATION_ID"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let corr: String = inv.chars().take(8).collect();
        let unit = e
            .get("USER_UNIT")
            .or_else(|| e.get("UNIT"))
            .and_then(Value::as_str)
            .unwrap_or("");

        let (eid, cat, level) =
            if matches!(mid, MSG_START | MSG_DONE | MSG_FAILED) && unit.ends_with(".timer") {
                (
                    0,
                    "Trigger".to_string(),
                    if mid == MSG_FAILED { "Error" } else { "Information" }.to_string(),
                )
            } else {
                match mid {
                    MSG_START => (100, "Task Started".to_string(), "Information".to_string()),
                    MSG_DONE => {
                        let jr = e.get("JOB_RESULT").and_then(Value::as_str);
                        if matches!(jr, None | Some("done")) {
                            (102, "Task completed".to_string(), "Information".to_string())
                        } else {
                            (102, "Task failed".to_string(), "Error".to_string())
                        }
                    }
                    MSG_FAILED => (103, "Action start failed".to_string(), "Error".to_string()),
                    MSG_EXIT => {
                        let st = e.get("EXIT_STATUS").and_then(Value::as_str);
                        if matches!(st, None | Some("0")) {
                            (201, "Action completed".to_string(), "Information".to_string())
                        } else {
                            (
                                201,
                                "Action completed with an error".to_string(),
                                "Warning".to_string(),
                            )
                        }
                    }
                    MSG_RESULT => (203, "Action failed to start".to_string(), "Error".to_string()),
                    MSG_SUCCESS => (102, "Task completed".to_string(), "Information".to_string()),
                    _ => {
                        let prio = e
                            .get("PRIORITY")
                            .and_then(Value::as_str)
                            .and_then(|s| s.parse::<i32>().ok())
                            .unwrap_or(6);
                        let lvl = if prio <= 3 {
                            "Error"
                        } else if prio == 4 {
                            "Warning"
                        } else {
                            "Information"
                        };
                        (0, "Output".to_string(), lvl.to_string())
                    }
                }
            };
        rows.push(HistoryRow {
            level,
            time: t,
            event_id: eid,
            category: cat,
            op: if eid > 0 { "Info".to_string() } else { String::new() },
            correlation: corr,
            message: msg,
        });
    }
    Some(rows)
}

#[derive(Debug, Clone)]
pub struct OverviewRun {
    pub task_id: String,
    pub name: String,
    pub location: String,
    pub start: Option<f64>,
    pub end: Option<f64>,
    pub code: Option<i32>,
    pub result: String,
    pub running: bool,
}

#[derive(Debug, Clone, Default)]
pub struct OverviewSummary {
    pub total: usize,
    pub running: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub stopped: usize,
}

pub fn overview(tools: &Tools, snap: &Snapshot, since_secs: u64) -> (Vec<OverviewRun>, OverviewSummary) {
    let mut services: HashMap<(String, String), &Task> = HashMap::new();
    for t in &snap.tasks {
        if t.kind == "timer" {
            services.insert((t.scope.clone(), t.service.clone()), t);
        }
    }
    let since_arg = format!("--since=-{since_secs}s");
    let m1 = format!("MESSAGE_ID={MSG_START}");
    let m2 = format!("MESSAGE_ID={MSG_DONE}");
    let m3 = format!("MESSAGE_ID={MSG_FAILED}");
    let m4 = format!("MESSAGE_ID={MSG_EXIT}");

    let mut runs: Vec<OverviewRun> = Vec::new();
    for scope in ["user", "system"] {
        let (rc, out, _) = tools.journal(scope, &[&since_arg, &m1, &m2, &m3, &m4], 20);
        if rc != 0 {
            continue;
        }
        let mut open_idx: HashMap<String, usize> = HashMap::new();
        for line in out.lines() {
            let Ok(e) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let unit = if scope == "user" {
                e.get("USER_UNIT").or_else(|| e.get("UNIT"))
            } else {
                e.get("UNIT").or_else(|| e.get("USER_UNIT"))
            }
            .and_then(Value::as_str)
            .unwrap_or("");
            let Some(&task) = services.get(&(scope.to_string(), unit.to_string())) else {
                continue;
            };
            let ts = usec(e.get("__REALTIME_TIMESTAMP"));
            let mid = e.get("MESSAGE_ID").and_then(Value::as_str).unwrap_or("");
            if mid == MSG_START {
                let idx = runs.len();
                runs.push(OverviewRun {
                    task_id: task.id.clone(),
                    name: task.name.clone(),
                    location: task.location(),
                    start: ts,
                    end: None,
                    code: None,
                    result: String::new(),
                    running: true,
                });
                open_idx.insert(unit.to_string(), idx);
            } else if mid == MSG_EXIT {
                if let Some(&idx) = open_idx.get(unit) {
                    if let Some(c) = e
                        .get("EXIT_STATUS")
                        .and_then(Value::as_str)
                        .and_then(|s| s.parse::<i32>().ok())
                    {
                        runs[idx].code = Some(c);
                    }
                }
            } else if mid == MSG_DONE || mid == MSG_FAILED {
                if let Some(idx) = open_idx.remove(unit) {
                    let r = &mut runs[idx];
                    r.end = ts;
                    r.running = false;
                    let res = e
                        .get("JOB_RESULT")
                        .and_then(Value::as_str)
                        .unwrap_or(if mid == MSG_DONE { "done" } else { "failed" });
                    if r.code.is_none() {
                        r.code = Some(if res == "done" { 0 } else { 1 });
                    }
                    r.result = result_text(r.code, Some(res));
                }
            }
        }
        for idx in open_idx.values().copied() {
            let tid = runs[idx].task_id.clone();
            let still_running = snap.tasks.iter().any(|x| x.id == tid && x.running);
            if still_running {
                runs[idx].result = HRESULT_RUNNING.to_string();
            } else {
                runs[idx].running = false;
                runs[idx].result = "No end recorded".to_string();
            }
        }
    }
    runs.sort_by(|a, b| {
        b.start
            .unwrap_or(0.0)
            .partial_cmp(&a.start.unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let summ = OverviewSummary {
        total: runs.len(),
        running: runs.iter().filter(|r| r.running).count(),
        succeeded: runs
            .iter()
            .filter(|r| !r.running && r.code == Some(0))
            .count(),
        failed: runs
            .iter()
            .filter(|r| !r.running && !matches!(r.code, None | Some(0)))
            .count(),
        stopped: runs
            .iter()
            .filter(|r| !r.running && r.code.is_none())
            .count(),
    };
    (runs, summ)
}

// ---------------------------------------------------------------------------
// Warnings, drop-in/cron builders, and guarded Changes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DangerWarning {
    pub head: String,
    pub text: String,
}

pub fn package_of(tools: &Tools, path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let (rc, out, _) = tools.run(&["dpkg-query", "-S", path], 10);
    if rc != 0 {
        return String::new();
    }
    for line in out.lines() {
        if let Some((pkg, _)) = line.split_once(": ") {
            return pkg
                .split(',')
                .next()
                .unwrap_or("")
                .split(':')
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
        }
    }
    String::new()
}

pub fn warning(task: &Task, op: &str, tools: &Tools) -> Option<DangerWarning> {
    let verb = match op {
        "run" => "Run",
        "end" => "End",
        "enable" => "Enable",
        "disable" => "Disable",
        "delete" => "Delete",
        "change" => "Change",
        "revert" => "Go back to the unit file's schedule of",
        _ => return None,
    };
    let q = format!("{verb} {}?", task.name);
    if task.kind == "cron" && task.admin {
        let etc = task.cron.as_ref().map(|c| c.etc.as_str()).unwrap_or("");
        let user = task
            .cron
            .as_ref()
            .and_then(|c| c.user.as_deref())
            .unwrap_or("root");
        let pkg = package_of(tools, etc);
        let mut text = format!(
            "{q}\n\nThis is a line of {etc}, a system file: cron runs it as {user}."
        );
        if !pkg.is_empty() {
            text.push_str(&format!(
                " The file belongs to the package {pkg}: at its next update dpkg will ask whether to keep \
                 your changed file or take the package's new one."
            ));
        }
        text.push_str(&format!(
            "\n\nThe whole file is copied to {} first. systemd asks for your password (polkit).",
            app_data().join("backups").display()
        ));
        return Some(DangerWarning {
            head: "Warning: this changes a system file.".to_string(),
            text,
        });
    }
    if task.kind == "timer" && task.admin {
        let what = match op {
            "run" => "starts its job now, as the system runs it (usually root).".to_string(),
            "end" => "stops its running job.".to_string(),
            "enable" => "makes it run on its schedule again.".to_string(),
            "disable" => "stops it from running on its schedule (until you enable it again).".to_string(),
            "delete" => {
                let real = etc_path(&task.fragment);
                if real.starts_with("/etc/systemd/system/") {
                    format!(
                        "removes {real} (a copy is kept in {}; putting it back needs root).",
                        app_data().join("deleted").display()
                    )
                } else {
                    format!(
                        "masks it: the package's timer file stays, systemd refuses to start it until it is \
                         unmasked (undo: Enable after `systemctl unmask {}`).",
                        task.unit
                    )
                }
            }
            "change" => format!(
                "writes a drop-in /etc/systemd/system/{}.d/{DROPIN}: the package's unit file is not changed, \
                 deleting the drop-in goes back to it.",
                task.unit
            ),
            "revert" => "deletes this app's drop-ins of it.".to_string(),
            _ => String::new(),
        };
        let pkg = if task.fragment.starts_with("/usr/") || task.fragment.starts_with("/lib/") {
            package_of(tools, &task.fragment)
        } else {
            String::new()
        };
        let of_pkg = if pkg.is_empty() {
            String::new()
        } else {
            format!(" of the package {pkg}")
        };
        let text = format!(
            "{q}\n\nThis is a system task{of_pkg}: this {what} systemd asks for your password (polkit)."
        );
        return Some(DangerWarning {
            head: "Warning: this changes a system task.".to_string(),
            text,
        });
    }
    if task.folder == "NFUA shell" && matches!(op, "end" | "disable" | "delete" | "change") {
        let prog = task
            .actions
            .first()
            .map(units::action_text)
            .unwrap_or_else(|| task.unit.clone());
        return Some(DangerWarning {
            head: "Warning: this task belongs to this shell.".to_string(),
            text: format!(
                "{q}\n\nIt runs one of this shell's own programs ({prog}); the shell may not work as expected \
                 without it."
            ),
        });
    }
    None
}

#[derive(Debug, Clone)]
pub struct TimerEditValue {
    pub schedule: Vec<String>,
    pub command: String,
    pub persistent: bool,
    pub random_delay: i64,
}

pub fn timer_dropins(new: &TimerEditValue, task: &Task) -> Result<Vec<(String, String)>, String> {
    let lines: Vec<String> = new
        .schedule
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if lines.is_empty() {
        return Err("A task needs at least one trigger (a schedule line).".to_string());
    }
    for x in &lines {
        let Some((k_raw, v_raw)) = x.split_once('=') else {
            return Err(format!(
                "Not a schedule line: {x:?} (one of {}=...)",
                TIMER_KEYS.join(", ")
            ));
        };
        let k = k_raw.trim();
        let v = v_raw.trim();
        if !TIMER_KEYS.contains(&k)
            || v.is_empty()
            || x.contains(['\n', '\r', '\0'])
            || v.ends_with('\\')
        {
            return Err(format!(
                "Not a schedule line: {x:?} (one of {}=...)",
                TIMER_KEYS.join(", ")
            ));
        }
        if k != "OnCalendar" && sched::parse_span(v).is_none() {
            return Err(format!("Not a time span: {x:?}"));
        }
    }
    let stamp = format!(
        "# Written by Task Scheduler ({}) on {}. Delete this file (and reload) to go back to the unit file.\n",
        units::APP,
        sched::format_iso_local(sched::now_epoch())
    );
    let mut tt = format!("{stamp}[Timer]\n");
    for k in TIMER_KEYS {
        tt.push_str(&format!("{k}=\n"));
    }
    for x in &lines {
        if let Some((k, v)) = x.split_once('=') {
            tt.push_str(&format!("{}={}\n", k.trim(), v.trim()));
        }
    }
    tt.push_str(&format!(
        "Persistent={}\n",
        if new.persistent { "true" } else { "false" }
    ));
    tt.push_str(&format!("RandomizedDelaySec={}\n", new.random_delay.max(0)));
    let mut out = vec![(task.unit.clone(), tt)];
    let cmd = new.command.trim();
    let old = task
        .actions
        .first()
        .map(units::action_text)
        .unwrap_or_default();
    if !cmd.is_empty() && cmd != old.trim() {
        if task.exec_count > 1 {
            return Err(format!(
                "This service runs {} commands: change them in its unit file.",
                task.exec_count
            ));
        }
        if cmd.contains(['\n', '\r', '\0']) || cmd.ends_with('\\') {
            return Err("The command must be one line.".to_string());
        }
        out.push((
            task.service.clone(),
            format!("{stamp}[Service]\nExecStart=\nExecStart={cmd}\n"),
        ));
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct CronEditValue {
    pub schedule: String,
    pub command: String,
    pub user: Option<String>,
}

pub fn cron_line(task: &Task, new: &CronEditValue) -> Result<String, String> {
    let spec = new
        .schedule
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let cmd = new.command.trim();
    if cmd.is_empty() || cmd.contains(['\n', '\r', '\0']) {
        return Err("The command must be one line and not empty.".to_string());
    }
    if spec.contains(['\r', '\0']) {
        return Err("The cron schedule cannot contain control characters.".to_string());
    }
    if spec.starts_with('@') {
        if !CRON_WORDS.contains(&spec.as_str()) {
            return Err(format!(
                "Unknown schedule {spec:?} ({})",
                CRON_WORDS.join(" ")
            ));
        }
    } else {
        if spec.split_whitespace().count() != 5 {
            return Err(
                "A cron schedule has five fields: minute hour day month weekday.".to_string(),
            );
        }
        sched::cron_next(&spec, None)
            .map_err(|e| format!("Not a cron schedule: {spec:?} ({e})"))?;
    }
    let mut out = format!("{spec} ");
    let c = task
        .cron
        .as_ref()
        .ok_or_else(|| "not a cron task".to_string())?;
    if c.system {
        let user = new
            .user
            .as_deref()
            .or(c.user.as_deref())
            .unwrap_or("root")
            .trim();
        let valid_user = !user.is_empty()
            && user
                .chars()
                .next()
                .map(|ch| ch.is_ascii_lowercase() || ch == '_')
                .unwrap_or(false)
            && user
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-' || ch == '$');
        if !valid_user {
            return Err(format!("Not a user name: {user:?}"));
        }
        out.push_str(user);
        out.push(' ');
    }
    out.push_str(cmd);
    if task.enabled {
        Ok(out)
    } else {
        Ok(format!("{DISABLED_TAG}{out}"))
    }
}

fn is_allowed_root_path(path: &str) -> bool {
    if path.contains("..") {
        return false;
    }
    if is_valid_etc_cron_file(path) {
        return true;
    }
    if let Some(rest) = path.strip_prefix("/etc/systemd/system/") {
        if let Some(unit) = rest.strip_suffix(".timer") {
            return is_unit_chars(unit);
        }
        if let Some((dir, fname)) = rest.split_once('/') {
            if fname == DROPIN && !dir.contains('/') {
                if let Some(unit) = dir.strip_suffix(".timer.d").or_else(|| dir.strip_suffix(".service.d")) {
                    return is_unit_chars(unit);
                }
            }
        }
    }
    false
}

fn is_unit_chars(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || ":_.@-".contains(c))
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|e| e.to_string())?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    Ok(())
}

pub struct Changes {
    pub tools: Tools,
}

impl Changes {
    pub fn new(tools: Tools) -> Self {
        Self { tools }
    }

    fn log(&self, what: &str, task_name: &str, undo: &str) -> Result<String, String> {
        let p = log_path();
        if let Some(parent) = p.parent() {
            ensure_private_dir(parent)?;
        }
        let line = format!(
            "{}\t{}\t{}\tundo: {}\n",
            sched::format_iso_local(sched::now_epoch()),
            what,
            task_name,
            undo
        );
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&p)
            .map_err(|e| e.to_string())?;
        f.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
        let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o600));
        Ok(line)
    }

    fn need(&self, task: &Task, op: &str, confirmed: bool) -> Result<(), String> {
        self.tools.guard()?;
        if !task.has_op(op) {
            return Err(format!("{}: '{op}' is not possible for this task.", task.name));
        }
        if warning(task, op, &self.tools).is_some() && !confirmed {
            return Err(format!(
                "{}: the warning was not confirmed; nothing was changed.",
                task.name
            ));
        }
        Ok(())
    }

    fn sc(&self, args: &[&str], scope: &str) -> Result<String, String> {
        let timeout = if scope == "system" { 600 } else { 30 };
        let (rc, out, err) = self.tools.systemctl(scope, args, timeout);
        if rc != 0 {
            let msg = if !err.trim().is_empty() {
                err.trim()
            } else {
                out.trim()
            };
            let detail = if msg.is_empty() {
                format!("exit {rc}")
            } else {
                clip_bytes(msg, 300).to_string()
            };
            return Err(format!(
                "systemctl {}{}: {detail}",
                if scope == "user" { "--user " } else { "" },
                args.join(" ")
            ));
        }
        Ok(out)
    }

    fn backup_dir(&self, kind: &str) -> Result<PathBuf, String> {
        ensure_private_dir(&app_data())?;
        let kind_dir = app_data().join(kind);
        ensure_private_dir(&kind_dir)?;
        let base = kind_dir.join(sched::format_stamp_local(sched::now_epoch()));
        let mut cand = base.clone();
        let mut i = 1_u32;
        while cand.exists() {
            i += 1;
            cand = PathBuf::from(format!("{}-{i}", base.display()));
        }
        ensure_private_dir(&cand)?;
        Ok(cand)
    }

    pub fn root(&self, op: &str, path: &str, text: Option<&str>) -> Result<(), String> {
        if !matches!(op, "write" | "remove") || !is_allowed_root_path(path) {
            return Err(format!("refused root path {path:?}"));
        }
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() % 1_000_000_000)
            .unwrap_or(0);
        let unit_arg = format!("--unit={}-write-{}-{ms}", units::APP, std::process::id());
        let desc_arg = format!("--description=Task Scheduler: {op} {path}");
        let b64 = text.map(|t| base64_encode(t.as_bytes()));
        let mut argv: Vec<&str> = vec![
            "systemd-run",
            "--quiet",
            "--wait",
            "--collect",
            "--expand-environment=no",
            "--service-type=oneshot",
            &unit_arg,
            &desc_arg,
            "-p",
            "NoNewPrivileges=yes",
            "-p",
            "PrivateNetwork=yes",
            "/bin/sh",
            "-c",
            ROOT_SCRIPT,
            "sh",
            op,
            path,
        ];
        if let Some(ref b) = b64 {
            argv.push(b.as_str());
        }
        let (rc, out, err) = self.tools.run(&argv, 600);
        if rc != 0 {
            let msg = if !err.trim().is_empty() {
                err.trim()
            } else {
                out.trim()
            };
            let detail = if msg.is_empty() {
                format!("exit {rc} (password refused?)")
            } else {
                clip_bytes(msg, 300).to_string()
            };
            return Err(format!("The root helper could not {op} {path}: {detail}"));
        }
        let lp = local_path(path);
        let back = if lp.exists() {
            Some(read_text(path))
        } else {
            None
        };
        let want = if op == "write" {
            text.map(str::to_string)
        } else {
            None
        };
        if back != want {
            return Err(format!("{path} does not hold what was written"));
        }
        Ok(())
    }

    pub fn run(&self, task: &Task, confirmed: bool) -> Result<String, String> {
        self.need(task, "run", confirmed)?;
        self.sc(&["start", "--no-block", &task.service], &task.scope)?;
        let sc = if task.scope == "user" { "--user " } else { "" };
        self.log(
            "RUN",
            &task.service,
            &format!("systemctl {sc}stop {} (End)", task.service),
        )
    }

    pub fn end(&self, task: &Task, confirmed: bool) -> Result<String, String> {
        self.need(task, "end", confirmed)?;
        self.sc(&["stop", &task.service], &task.scope)?;
        let sc = if task.scope == "user" { "--user " } else { "" };
        self.log(
            "END",
            &task.service,
            &format!("systemctl {sc}start {} (Run)", task.service),
        )
    }

    pub fn enable(&self, task: &Task, confirmed: bool) -> Result<String, String> {
        self.need(task, "enable", confirmed)?;
        if task.kind == "cron" {
            let c = task.cron.as_ref().ok_or("missing cron meta")?;
            let stripped = c
                .text
                .trim()
                .strip_prefix(DISABLED_TAG.trim())
                .unwrap_or(c.text.trim())
                .trim()
                .to_string();
            return self.edit_cron_line(task, "ENABLE", Some(&stripped));
        }
        self.sc(&["enable", "--now", &task.unit], &task.scope)?;
        let sc = if task.scope == "user" { "--user " } else { "" };
        self.log(
            "ENABLE",
            &task.unit,
            &format!("systemctl {sc}disable --now {}", task.unit),
        )
    }

    pub fn disable(&self, task: &Task, confirmed: bool) -> Result<String, String> {
        self.need(task, "disable", confirmed)?;
        if task.kind == "cron" {
            let c = task.cron.as_ref().ok_or("missing cron meta")?;
            let line = format!("{DISABLED_TAG}{}", c.text.trim());
            return self.edit_cron_line(task, "DISABLE", Some(&line));
        }
        self.sc(&["disable", "--now", &task.unit], &task.scope)?;
        let sc = if task.scope == "user" { "--user " } else { "" };
        self.log(
            "DISABLE",
            &task.unit,
            &format!("systemctl {sc}enable --now {}", task.unit),
        )
    }

    pub fn delete(&self, task: &Task, confirmed: bool) -> Result<String, String> {
        self.need(task, "delete", confirmed)?;
        if task.kind == "cron" {
            return self.edit_cron_line(task, "DELETE", None);
        }
        if task.owned {
            return self.delete_own(task);
        }
        let ud = unit_dir();
        let sc = if task.scope == "user" { "--user " } else { "" };
        if task.scope == "user" && Path::new(&task.fragment).parent() == Some(ud.as_path()) {
            let d = self.backup_dir("deleted")?;
            let _ = self.sc(&["disable", "--now", &task.unit], "user");
            let dst = d.join(&task.unit);
            fs::rename(&task.fragment, &dst).map_err(|e| e.to_string())?;
            let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o600));
            let dd = ud.join(format!("{}.d", task.unit));
            if dd.is_dir() {
                let dst_dd = d.join(format!("{}.d", task.unit));
                fs::rename(&dd, &dst_dd).map_err(|e| e.to_string())?;
                let _ = fs::set_permissions(&dst_dd, fs::Permissions::from_mode(0o700));
            }
            self.sc(&["daemon-reload"], "user")?;
            return self.log(
                "DELETE",
                &task.unit,
                &format!(
                    "mv {}/{} {}/ && systemctl --user daemon-reload && systemctl --user enable --now {}",
                    d.display(),
                    task.unit,
                    ud.display(),
                    task.unit
                ),
            );
        }
        let real = etc_path(&task.fragment);
        if task.scope == "system"
            && real.starts_with("/etc/systemd/system/")
            && real.ends_with(".timer")
        {
            let d = self.backup_dir("deleted")?;
            let copied = d.join(&task.unit);
            fs::copy(local_path(&real), &copied).map_err(|e| e.to_string())?;
            let _ = fs::set_permissions(&copied, fs::Permissions::from_mode(0o600));
            let _ = self.sc(&["disable", "--now", &task.unit], "system");
            self.root("remove", &real, None)?;
            self.sc(&["daemon-reload"], "system")?;
            return self.log(
                "DELETE",
                &task.unit,
                &format!(
                    "a copy is in {}; to put it back (as root): cp {}/{} /etc/systemd/system/ && systemctl daemon-reload && systemctl enable --now {}",
                    d.display(),
                    d.display(),
                    task.unit,
                    task.unit
                ),
            );
        }
        self.sc(&["mask", "--now", &task.unit], &task.scope)?;
        let extra = if task.enabled {
            format!(" && systemctl {sc}enable --now {}", task.unit)
        } else {
            String::new()
        };
        self.log(
            "DELETE (mask)",
            &task.unit,
            &format!("systemctl {sc}unmask {}{extra}", task.unit),
        )
    }

    fn delete_own(&self, task: &Task) -> Result<String, String> {
        let d = self.backup_dir("deleted")?;
        let _ = self.sc(&["disable", "--now", &task.unit], "user");
        if task.running {
            let _ = self.sc(&["stop", &task.service], "user");
        }
        let ud = unit_dir();
        let mut moved = Vec::new();
        for n in [&task.unit, &task.service] {
            let src = ud.join(n);
            if src.exists() && units::is_own_file(&src) {
                let dst = d.join(n);
                fs::rename(&src, &dst).map_err(|e| e.to_string())?;
                let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o600));
                moved.push(n.clone());
            }
        }
        self.sc(&["daemon-reload"], "user")?;
        self.log(
            "DELETE",
            &task.unit,
            &format!(
                "mv {}/{{{}}} {}/ && systemctl --user daemon-reload && systemctl --user enable --now {}",
                d.display(),
                moved.join(","),
                ud.display(),
                task.unit
            ),
        )?;
        Ok(d.to_string_lossy().into_owned())
    }

    pub fn change_timer(
        &self,
        task: &Task,
        new: &TimerEditValue,
        confirmed: bool,
    ) -> Result<String, String> {
        self.need(task, "change", confirmed)?;
        let files = timer_dropins(new, task)?;
        let opts: Vec<(String, Option<String>)> =
            files.into_iter().map(|(u, t)| (u, Some(t))).collect();
        self.write_dropins(task, &opts, "CHANGE")
    }

    pub fn change_cron(
        &self,
        task: &Task,
        new: &CronEditValue,
        confirmed: bool,
    ) -> Result<String, String> {
        self.need(task, "change", confirmed)?;
        let line = cron_line(task, new)?;
        self.edit_cron_line(task, "CHANGE", Some(&line))
    }

    pub fn revert(&self, task: &Task, confirmed: bool) -> Result<String, String> {
        self.need(task, "revert", confirmed)?;
        let files = vec![(task.unit.clone(), None), (task.service.clone(), None)];
        self.write_dropins(task, &files, "REVERT")
    }

    fn dropin_path(&self, task: &Task, unit: &str) -> String {
        if task.scope == "system" {
            format!("/etc/systemd/system/{unit}.d/{DROPIN}")
        } else {
            unit_dir()
                .join(format!("{unit}.d"))
                .join(DROPIN)
                .to_string_lossy()
                .into_owned()
        }
    }

    fn write_dropins(
        &self,
        task: &Task,
        files: &[(String, Option<String>)],
        what: &str,
    ) -> Result<String, String> {
        let bdir = self.backup_dir("backups")?;
        let mut saved = false;
        for (unit, text) in files {
            let path = self.dropin_path(task, unit);
            let lp = local_path(&path);
            if lp.exists() {
                let dd = bdir.join(format!("{unit}.d"));
                ensure_private_dir(&dd)?;
                let dst = dd.join(DROPIN);
                fs::copy(&lp, &dst).map_err(|e| e.to_string())?;
                let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o600));
                saved = true;
            } else if text.is_none() {
                continue;
            }
            if task.scope == "system" {
                self.root(
                    if text.is_some() { "write" } else { "remove" },
                    &path,
                    text.as_deref(),
                )?;
            } else if let Some(t) = text {
                let p = Path::new(&path);
                if let Some(parent) = p.parent() {
                    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                let tmp = PathBuf::from(format!("{path}.tmp"));
                fs::write(&tmp, t).map_err(|e| e.to_string())?;
                fs::rename(&tmp, p).map_err(|e| e.to_string())?;
            } else {
                let p = Path::new(&path);
                let _ = fs::remove_file(p);
                if let Some(parent) = p.parent() {
                    let _ = fs::remove_dir(parent);
                }
            }
        }
        self.sc(&["daemon-reload"], &task.scope)?;
        if task.enabled {
            self.sc(&["restart", &task.unit], &task.scope)?;
        }
        let undo = if saved {
            format!(
                "the previous drop-ins are in {} (copy them back and reload)",
                bdir.display()
            )
        } else {
            format!(
                "Task Scheduler > Use the unit file's schedule (deletes {})",
                self.dropin_path(task, &task.unit)
            )
        };
        self.log(what, &task.unit, &undo)
    }

    fn edit_cron_line(
        &self,
        task: &Task,
        what: &str,
        new_line: Option<&str>,
    ) -> Result<String, String> {
        let c = task.cron.as_ref().ok_or("missing cron meta")?;
        let text = if c.system {
            read_text(&c.etc)
        } else {
            let (rc, out, err) = self.tools.run(&["crontab", "-l"], 15);
            if rc != 0 {
                return Err(format!("crontab -l: {}", err.trim()));
            }
            out
        };
        let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
        let no = c.line;
        if no == 0 || no > lines.len() || lines[no - 1] != c.text {
            let target = if c.etc.is_empty() { "The crontab" } else { &c.etc };
            return Err(format!(
                "{target} changed since it was read: press Refresh and try again."
            ));
        }
        let bdir = self.backup_dir("backups")?;
        let bname = bdir.join(if c.system {
            Path::new(&c.etc)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("crontab")
        } else {
            "crontab.txt"
        });
        fs::write(&bname, &text).map_err(|e| e.to_string())?;
        let _ = fs::set_permissions(&bname, fs::Permissions::from_mode(0o600));

        if let Some(nl) = new_line {
            lines[no - 1] = nl.to_string();
        } else {
            lines.remove(no - 1);
        }
        let mut out = lines.join("\n");
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        let undo = if c.system {
            self.root("write", &c.etc, Some(&out))?;
            format!(
                "a copy of the whole file is {}; put it back as root (or Task Scheduler: Edit the line)",
                bname.display()
            )
        } else {
            let tmp = bdir.join("crontab.new");
            fs::write(&tmp, &out).map_err(|e| e.to_string())?;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
            let tmp_s = tmp.to_string_lossy().into_owned();
            let (rc, o, err) = self.tools.run(&["crontab", &tmp_s], 15);
            if rc != 0 {
                let m = if !err.trim().is_empty() { err.trim() } else { o.trim() };
                return Err(format!("crontab: {}", clip_bytes(m, 300)));
            }
            format!("crontab {}", bname.display())
        };
        let target = if c.etc.is_empty() { "crontab" } else { &c.etc };
        self.log(&format!("CRON {what}"), &format!("{target} line {no}"), &undo)
    }

    pub fn create(&self, spec_in: &TaskSpec) -> Result<String, String> {
        self.tools.guard()?;
        let mut spec = spec_in.clone();
        if spec.author.is_empty() {
            spec.author = units::current_user_name();
        }
        if spec.created.is_none() {
            spec.created = Some(sched::now_epoch());
        }
        let ud = unit_dir();
        fs::create_dir_all(&ud).map_err(|e| e.to_string())?;
        let sl = units::free_slug(&spec.name, &ud);
        let (tname, ttext, sname, stext) = units::render_unit_pair(&spec, &sl)?;
        for (n, text) in [(&sname, &stext), (&tname, &ttext)] {
            let p = ud.join(n);
            let tmp = ud.join(format!("{n}.tmp"));
            fs::write(&tmp, text).map_err(|e| e.to_string())?;
            fs::rename(&tmp, &p).map_err(|e| e.to_string())?;
        }
        self.sc(&["daemon-reload"], "user")?;
        if spec.enabled {
            self.sc(&["enable", "--now", &tname], "user")?;
        }
        self.log(
            "CREATE",
            &tname,
            &format!(
                "Delete it in Task Scheduler, or: systemctl --user disable --now {tname}; rm {}/{{{tname},{sname}}}; systemctl --user daemon-reload",
                ud.display()
            ),
        )?;
        Ok(tname)
    }

    pub fn update(&self, task: &Task, spec_in: &TaskSpec) -> Result<String, String> {
        self.need(task, "edit", false)?;
        if !task.owned {
            return Err("Only tasks created here can be changed.".to_string());
        }
        let mut spec = spec_in.clone();
        spec.created = task
            .spec
            .as_ref()
            .and_then(|s| s.created)
            .or(task.created)
            .or_else(|| Some(sched::now_epoch()));
        if spec.author.is_empty() {
            spec.author = task
                .spec
                .as_ref()
                .map(|s| s.author.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(units::current_user_name);
        }
        let ud = unit_dir();
        let sl = units::split_unit(&task.unit)
            .map(|(_, s)| s.to_string())
            .unwrap_or_else(|| units::slug(&spec.name));
        let (tname, ttext, sname, stext) = units::render_unit_pair(&spec, &sl)?;
        let bdir = self.backup_dir("backups")?;
        for (n, text) in [(&sname, &stext), (&tname, &ttext)] {
            let p = ud.join(n);
            if p.exists() {
                let dst = bdir.join(n);
                fs::copy(&p, &dst).map_err(|e| e.to_string())?;
                let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o600));
            }
            let tmp = ud.join(format!("{n}.tmp"));
            fs::write(&tmp, text).map_err(|e| e.to_string())?;
            fs::rename(&tmp, &p).map_err(|e| e.to_string())?;
        }
        self.sc(&["daemon-reload"], "user")?;
        if spec.enabled && !task.enabled {
            self.sc(&["enable", "--now", &tname], "user")?;
        } else if !spec.enabled && task.enabled {
            self.sc(&["disable", "--now", &tname], "user")?;
        } else if spec.enabled {
            self.sc(&["restart", &tname], "user")?;
        }
        self.log(
            "CHANGE",
            &tname,
            &format!(
                "cp {}/{{{tname},{sname}}} {}/ && systemctl --user daemon-reload",
                bdir.display(),
                ud.display()
            ),
        )?;
        Ok(tname)
    }

    pub fn export(&self, task: &Task, folder: &Path) -> Result<Vec<PathBuf>, String> {
        if !task.has_op("export") {
            return Err("Only tasks created here can be exported.".to_string());
        }
        let ud = unit_dir();
        let mut out = Vec::new();
        for n in [&task.unit, &task.service] {
            let src = ud.join(n);
            let dst = folder.join(n);
            fs::copy(&src, &dst).map_err(|e| e.to_string())?;
            out.push(dst);
        }
        Ok(out)
    }
}

pub fn dry_run(spec_in: &TaskSpec) -> Result<Vec<(PathBuf, String)>, String> {
    let ud = unit_dir();
    let mut spec = spec_in.clone();
    if spec.created.is_none() {
        spec.created = Some(sched::now_epoch());
    }
    let sl = units::free_slug(&spec.name, &ud);
    let (tname, ttext, sname, stext) = units::render_unit_pair(&spec, &sl)?;
    Ok(vec![(ud.join(tname), ttext), (ud.join(sname), stext)])
}

/// Systemd D-Bus unit object path encoding (`bus_label_escape`, mirrors `app._bus_escape`).
pub fn bus_escape(name: &str) -> String {
    if name.is_empty() {
        return "_".to_string();
    }
    let mut out = String::with_capacity(name.len() + 8);
    for (i, &b) in name.as_bytes().iter().enumerate() {
        let is_alpha = b.is_ascii_alphabetic();
        let is_digit = b.is_ascii_digit();
        if is_alpha || (i > 0 && is_digit) {
            out.push(b as char);
        } else {
            out.push_str(&format!("_{b:02x}"));
        }
    }
    out
}

/// Units the open window shows (timers and the services they start), shared with the
/// bus listener threads so they can ignore signals about every other unit.
#[derive(Debug, Default, Clone)]
pub struct WatchedUnits {
    names: HashSet<String>,
    labels: HashSet<String>,
}

impl WatchedUnits {
    pub fn from_snapshot(snap: &Snapshot) -> Self {
        let mut w = Self::default();
        for t in snap.tasks.iter().filter(|t| t.kind == "timer") {
            for name in [&t.unit, &t.service] {
                if !name.is_empty() {
                    w.labels.insert(bus_escape(name));
                    w.names.insert(name.clone());
                }
            }
        }
        w
    }
}

pub type SharedWatchedUnits = Arc<std::sync::RwLock<WatchedUnits>>;

const SYSTEMD_PATH: &str = "/org/freedesktop/systemd1";
const SYSTEMD_UNIT_PREFIX: &str = "/org/freedesktop/systemd1/unit/";

/// Whether a systemd signal can change what Task Scheduler shows.
///
/// systemd sends signals for every unit on the machine (sessions, scopes, mounts, any
/// service starting or stopping). Treating all of them as "tasks changed" made a busy
/// machine rescan every few hundred milliseconds; each rescan blocks the window for about
/// a second, so clicks and keys only showed up after long delays. Worse, a scan itself
/// makes systemd load the units it asks about and unload them again (hundreds of
/// `UnitNew` / `UnitRemoved` pairs per scan), so the window kept rescanning itself every
/// ~2 s. Only timers, the services of shown timers, their jobs and unit-file reloads
/// matter; a new timer always comes with `Reloading` / `UnitFilesChanged`.
pub fn bus_signal_relevant(
    path: &str,
    member: &str,
    unit_arg: Option<&str>,
    watched: &WatchedUnits,
) -> bool {
    if path == SYSTEMD_PATH {
        return match member {
            "UnitFilesChanged" | "Reloading" => true,
            "JobNew" | "JobRemoved" => unit_arg
                .is_some_and(|u| u.ends_with(".timer") || watched.names.contains(u)),
            // Load / garbage-collect churn, caused among others by our own scans.
            "UnitNew" | "UnitRemoved" => false,
            _ => false,
        };
    }
    if let Some(label) = path.strip_prefix(SYSTEMD_UNIT_PREFIX) {
        return label.ends_with("_2etimer") || watched.labels.contains(label);
    }
    false
}

fn bus_signal_unit_arg(m: &zbus::Message, member: &str) -> Option<String> {
    use zbus::zvariant::OwnedObjectPath;
    let body = m.body();
    match member {
        "JobNew" => body
            .deserialize::<(u32, OwnedObjectPath, String)>()
            .ok()
            .map(|(_, _, u)| u),
        "JobRemoved" => body
            .deserialize::<(u32, OwnedObjectPath, String, String)>()
            .ok()
            .map(|(_, _, u, _)| u),
        _ => None,
    }
}

/// Optional background D-Bus systemd signal listener (user + system bus).
/// Disabled whenever `NFUA_TASKSCHED_BIN` is set or `NFUA_TASKSCHED_BUS=off`.
/// Only signals that [`bus_signal_relevant`] accepts mark the list dirty.
pub fn spawn_bus_watcher(
    dirty: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    watched: SharedWatchedUnits,
) {
    if test_env_var("NFUA_TASKSCHED_BIN").is_some()
        || test_env_var("NFUA_TASKSCHED_BUS").as_deref() == Some("off")
    {
        return;
    }
    for is_session in [true, false] {
        let dirty = Arc::clone(&dirty);
        let stop = Arc::clone(&stop);
        let watched = Arc::clone(&watched);
        let _ = std::thread::Builder::new()
            .name(if is_session { "dbus-user" } else { "dbus-sys" }.to_string())
            .spawn(move || {
                let conn = if is_session {
                    zbus::blocking::Connection::session()
                } else {
                    zbus::blocking::Connection::system()
                };
                let Ok(conn) = conn else {
                    return;
                };
                let _ = conn.call_method(
                    Some("org.freedesktop.systemd1"),
                    "/org/freedesktop/systemd1",
                    Some("org.freedesktop.systemd1.Manager"),
                    "Subscribe",
                    &(),
                );
                let Ok(rule) = zbus::MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .sender("org.freedesktop.systemd1")
                    .map(|b| b.build())
                else {
                    return;
                };
                let Ok(iter) = zbus::blocking::MessageIterator::for_match_rule(rule, &conn, Some(32)) else {
                    return;
                };
                for msg in iter {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(m) = msg else {
                        continue;
                    };
                    let header = m.header();
                    let path = header.path().map(|p| p.as_str()).unwrap_or("");
                    let member = header.member().map(|n| n.as_str()).unwrap_or("");
                    let unit_arg = if path == SYSTEMD_PATH {
                        bus_signal_unit_arg(&m, member)
                    } else {
                        None
                    };
                    let relevant = watched
                        .read()
                        .map(|w| bus_signal_relevant(path, member, unit_arg.as_deref(), &w))
                        .unwrap_or(true);
                    if relevant {
                        dirty.store(true, Ordering::Relaxed);
                        crate::wake::notify();
                    }
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watched(names: &[&str]) -> WatchedUnits {
        let mut w = WatchedUnits::default();
        for n in names {
            w.names.insert(n.to_string());
            w.labels.insert(bus_escape(n));
        }
        w
    }

    #[test]
    fn bus_signals_about_unrelated_units_are_ignored() {
        let w = watched(&["logrotate.timer", "logrotate.service"]);
        // Sessions, scopes and unrelated services change all the time on a busy machine.
        assert!(!bus_signal_relevant(
            "/org/freedesktop/systemd1/unit/session_2d3_2escope",
            "PropertiesChanged",
            None,
            &w
        ));
        assert!(!bus_signal_relevant(
            "/org/freedesktop/systemd1/unit/xvfb_2dtest_2eservice",
            "PropertiesChanged",
            None,
            &w
        ));
        assert!(!bus_signal_relevant(
            "/org/freedesktop/systemd1",
            "JobRemoved",
            Some("run-u42.service"),
            &w
        ));
        assert!(!bus_signal_relevant("/org/freedesktop/systemd1", "JobNew", None, &w));
        assert!(!bus_signal_relevant(
            "/org/freedesktop/systemd1",
            "UnitNew",
            Some("session-9.scope"),
            &w
        ));
        assert!(!bus_signal_relevant("/org/freedesktop/login1", "PropertiesChanged", None, &w));
    }

    #[test]
    fn bus_signals_about_shown_tasks_are_kept() {
        let w = watched(&["logrotate.timer", "logrotate.service"]);
        assert!(bus_signal_relevant(
            "/org/freedesktop/systemd1/unit/logrotate_2eservice",
            "PropertiesChanged",
            None,
            &w
        ));
        // Any timer, even one that is not in the list yet.
        assert!(bus_signal_relevant(
            "/org/freedesktop/systemd1/unit/brand_2dnew_2etimer",
            "PropertiesChanged",
            None,
            &w
        ));
        assert!(bus_signal_relevant(
            "/org/freedesktop/systemd1",
            "JobRemoved",
            Some("logrotate.service"),
            &w
        ));
        // Loading / unloading a shown unit (what every scan's `systemctl show` causes)
        // is not a change: reacting to it made each scan trigger the next one.
        for member in ["UnitNew", "UnitRemoved"] {
            assert!(!bus_signal_relevant(
                "/org/freedesktop/systemd1",
                member,
                Some("logrotate.service"),
                &w
            ));
            assert!(!bus_signal_relevant(
                "/org/freedesktop/systemd1",
                member,
                Some("brand-new.timer"),
                &w
            ));
        }
        assert!(bus_signal_relevant("/org/freedesktop/systemd1", "UnitFilesChanged", None, &w));
        assert!(bus_signal_relevant("/org/freedesktop/systemd1", "Reloading", None, &w));
    }

    #[test]
    fn bus_escape_matches_systemd() {
        assert_eq!(bus_escape(""), "_");
        assert_eq!(bus_escape("0anacron.timer"), "_30anacron_2etimer");
        assert_eq!(bus_escape("backup-photos.timer"), "backup_2dphotos_2etimer");
    }

    #[test]
    fn result_text_codes() {
        assert_eq!(result_text(Some(0), Some("success")), HRESULT_OK);
        assert_eq!(result_text(Some(2), Some("exit-code")), "Exit code 2. (0x2)");
        assert!(result_text(None, Some("timeout")).contains("0x41306"));
    }

    #[test]
    fn allow_list_blocks_traversal_and_arbitrary_paths() {
        assert!(is_allowed_root_path("/etc/crontab"));
        assert!(is_allowed_root_path("/etc/cron.d/nightly_job"));
        assert!(is_allowed_root_path("/etc/systemd/system/foo.timer"));
        assert!(is_allowed_root_path(
            "/etc/systemd/system/foo.timer.d/90-nfua-tasksched.conf"
        ));
        assert!(!is_allowed_root_path("/etc/passwd"));
        assert!(!is_allowed_root_path("/etc/cron.d/../passwd"));
        assert!(!is_allowed_root_path("/etc/systemd/system/foo.service"));
    }

    #[test]
    fn cron_lines_parse_enabled_and_disabled() {
        let text = "# comment\nSHELL=/bin/sh\n0 3 * * * /usr/bin/true\n#nfua-task-disabled# 15 4 * * * /usr/bin/false\n";
        let parsed = cron_lines(text, false);
        assert_eq!(parsed.len(), 2);
        assert!(parsed[0].4);
        assert_eq!(parsed[0].1, "0 3 * * *");
        assert!(!parsed[1].4);
        assert_eq!(parsed[1].1, "15 4 * * *");
    }

    #[test]
    fn agent_gate_fails_closed_on_fake_proc() {
        let tmp = env::temp_dir().join(format!("nfua-ts-gate-{}", std::process::id()));
        let p = tmp.join("42");
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("environ"), b"PATH=/usr/bin\0CLAUDE_CODE=1\0").unwrap();
        fs::write(p.join("comm"), "agent\n").unwrap();
        fs::write(p.join("stat"), "42 (agent) S 1 42 42 0 -1\n").unwrap();
        let hit = agent_in_chain(Some(42), &tmp);
        assert_eq!(hit.as_deref(), Some("42 (agent)"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn agent_gate_stops_cleanly_at_user_systemd() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = PathBuf::from(format!("/tmp/nfua-rust-lab-ts-sd-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let p_app = tmp.join("200");
        let p_sd = tmp.join("100");
        fs::create_dir_all(&p_app).unwrap();
        fs::create_dir_all(&p_sd).unwrap();
        fs::write(p_app.join("environ"), b"PATH=/usr/bin\0").unwrap();
        fs::write(p_app.join("stat"), "200 (nfua-tasksched) S 100 100 100\n").unwrap();

        fs::write(p_sd.join("stat"), "100 (systemd) S 1 100 100\n").unwrap();
        fs::write(p_sd.join("cmdline"), b"/usr/lib/systemd/systemd\0--user\0").unwrap();
        let sd_env = p_sd.join("environ");
        fs::write(&sd_env, b"PATH=/usr/bin\0").unwrap();
        fs::set_permissions(&sd_env, fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(agent_in_chain(Some(200), &tmp), None);

        // Non-systemd unreadable ancestor still fails closed
        fs::write(p_sd.join("stat"), "100 (other) S 1 100 100\n").unwrap();
        fs::write(p_sd.join("cmdline"), b"/usr/bin/other\0").unwrap();
        assert!(agent_in_chain(Some(200), &tmp).is_some());

        let _ = fs::set_permissions(&sd_env, fs::Permissions::from_mode(0o600));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn clip_bytes_never_splits_a_character() {
        assert_eq!(clip_bytes("abc", 10), "abc");
        assert_eq!(clip_bytes("abcdef", 3), "abc");
        assert_eq!(clip_bytes("", 0), "");
        // 'ї' is 2 bytes: a cut at 1 must back off to 0, not panic.
        assert_eq!(clip_bytes("їжак", 1), "");
        assert_eq!(clip_bytes("їжак", 3), "ї");
        let long = format!("Failed to start {}.timer: unit not found", "завдання".repeat(40));
        for n in 0..long.len() + 2 {
            let c = clip_bytes(&long, n);
            assert!(c.len() <= n && long.starts_with(c));
        }
    }

    #[test]
    fn source_has_no_byte_slice_truncation_of_messages() {
        let src = include_str!("model.rs");
        let pat = concat!(".len().min(", "200)]");
        let pat2 = concat!(".len().min(", "300)]");
        assert!(!src.contains(pat) && !src.contains(pat2), "use clip_bytes()");
    }

    #[test]
    fn dropin_rejects_cr_nul_and_line_continuation_and_test_harness_gated() {
        let t = Task {
            id: "user:demo".into(),
            name: "demo".into(),
            folder: String::new(),
            kind: "timer".into(),
            scope: "user".into(),
            status: "Ready".into(),
            enabled: true,
            running: false,
            triggers: Vec::new(),
            next_run: None,
            last_run: None,
            last_code: None,
            last_result: String::new(),
            author: String::new(),
            created: None,
            description: String::new(),
            actions: Vec::new(),
            settings: TaskSettings::default(),
            has_settings: false,
            owned: false,
            spec: None,
            unit: "demo.timer".into(),
            service: "demo.service".into(),
            paths: Vec::new(),
            raw: String::new(),
            ops: BTreeSet::new(),
            note: String::new(),
            admin: false,
            fragment: String::new(),
            cron: None,
            exec_count: 1,
        };
        for bad in ["OnCalendar=daily\rExecStart=/bin/sh", "OnCalendar=daily\0x", "OnCalendar=daily\\"] {
            let v = TimerEditValue {
                schedule: vec![bad.into()],
                command: String::new(),
                persistent: true,
                random_delay: 0,
            };
            assert!(timer_dropins(&v, &t).is_err(), "expected dropin rejection for {bad:?}");
        }
        for bad_cmd in ["/bin/true\r[Service]", "/bin/true\0", "/bin/true\\"] {
            let v = TimerEditValue {
                schedule: vec!["OnCalendar=daily".into()],
                command: bad_cmd.into(),
                persistent: true,
                random_delay: 0,
            };
            assert!(timer_dropins(&v, &t).is_err(), "expected cmd rejection for {bad_cmd:?}");
        }

        // Production (harness_env=false) never honours test env overrides.
        assert!(!harness_allowed_with(false, false, false, Some("unix:path=/tmp/p")));
        // Automation spoofing NFUA_HARNESS on real bus is rejected.
        assert!(!harness_allowed_with(false, true, true, Some("unix:path=/run/user/1000/bus")));
        assert!(!harness_allowed_with(false, true, true, None));
        // Real hidden/noscreen harnesses are allowed.
        assert!(harness_allowed_with(false, true, true, Some("unix:path=/tmp/dbus-priv")));
        assert!(harness_allowed_with(false, true, true, Some("unix:path=/nonexistent/no-bus")));
    }
}
