//! `nfua-lockscreend-rs`: Fail-closed Rust lock-screen daemon replacing
//! `nfua-lockscreen --daemon` (`lockscreen/main.py`) with zero PyGObject overhead.
//!
//! Fail-closed contract (1:1 parity with `lockscreen/main.py`, `locker.py`, `xprobe.py`):
//! - Single-instance `flock` (`nfua-lockscreen`).
//! - Listens on logind (`$NFUA_LOCKSCREEN_LOGIND_BUS` in tests, else system bus)
//!   for `Session.Lock`, `Session.Unlock` (strictly filtered to OUR session object path!),
//!   `Manager.PrepareForSleep`, and `NameOwnerChanged` for logind restart recovery.
//! - Holds a logind `sleep` delay inhibitor while awake; on `PrepareForSleep(true)`,
//!   arms `until-locked` must-lock mode, triggers the locker, and waits until the lock
//!   is verified (`locked-<pid>` marker + live locker + live `xsecurelock_pid` + X11
//!   keyboard & pointer grabs held via RAII `XGrabProbe`) or the logind delay budget
//!   expires, logging loudly and retrying (and ending any ineffective lock) on wake.
//! - Checks the persistent `was-locked` marker (`~/.local/state/nfua/lockscreen/was-locked`,
//!   plus runtime compat path) at startup for fail-closed reboot/crash recovery.
//! - Fail-closed `wakeup_password_enabled()`: only explicit `false` disables lock-before-sleep;
//!   any missing/corrupt/unreadable config defaults to `true`.
//! - Exposes `io.github.nfuaos.LockScreen` (`/io/github/nfuaos/LockScreen`: `Lock`,
//!   `GetLocked`) on the session bus when available.

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::lockwatch;
use nfua_common_rs::paths;
use crate::{
    app_dir_path, connect_system_safe, format_local_datetime, in_hidden_test, is_live_session,
    name_owner_rule, proc_alive, proc_argv_basename_is, proc_cmdline_contains, proc_descends,
    push_server_fds, send_notification, signal_rule, spawn_signal_fanin, SignalPipe, XGrabProbe,
    XssIdleProbe,
};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use zbus::blocking::Connection;
use zbus::interface;
use zbus::zvariant::{OwnedFd as ZOwnedFd, OwnedObjectPath};

const APP: &str = "nfua-lockscreen";
const FILES: &str = "lockscreen";
const VERSION: &str = "1.0";
const SLEEP_WHY: &str = "Lock the screen before the PC sleeps";
const SLEEP_WAIT_DEFAULT: f64 = 4.5;
const SLEEP_WAIT_MAX: f64 = 8.0;
const DBUS_NAME: &str = "io.github.nfuaos.LockScreen";
const DBUS_PATH: &str = "/io/github/nfuaos/LockScreen";
const SCREENSAVER_DBUS_NAME: &str = "org.freedesktop.ScreenSaver";
const SCREENSAVER_DBUS_PATH: &str = "/org/freedesktop/ScreenSaver";
const SCREENSAVER_ALT_PATH: &str = "/ScreenSaver";

const HELP: &str = "\
nfua-lockscreend-rs: fail-closed Rust lock screen watcher daemon.

    nfua-lockscreend-rs --daemon      run the resident lock watcher
    nfua-lockscreend-rs --lock        trigger lock on the running daemon (SIGUSR1)
    nfua-lockscreend-rs --status      print JSON status (read-only)
    nfua-lockscreend-rs --get KEY     print effective setting as JSON
    nfua-lockscreend-rs --set K=V     validate and write setting(s)
    nfua-lockscreend-rs --keys        list settings table (--json for schema)
    nfua-lockscreend-rs --quit        stop the running daemon
    nfua-lockscreend-rs --version     print version";

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "background",
        KeySpec::word("blue", &["blue", "wallpaper", "picture", "slideshow"], "lock background mode"),
    );
    t.insert("picture", KeySpec::text("", 1000, true, "picture file for background=picture"));
    t.insert("slideshow_folder", KeySpec::text("", 1000, true, "folder for background=slideshow"));
    t.insert("slideshow_minutes", KeySpec::int(30, 1, 1440, "minutes between slideshow pictures"));
    t.insert("signin_picture", KeySpec::bool(true, "blurred background on sign-in screen"));
    t.insert("clock_24h", KeySpec::bool(true, "24-hour clock"));
    t.insert("show_date", KeySpec::bool(true, "show date under clock"));
    t.insert("user_picture", KeySpec::text("~/.face", 1000, true, "round user picture path"));
    t.insert("smooth_text", KeySpec::bool(false, "smooth text on lock screen (off: hard-pixel)"));
    t.insert("show_network", KeySpec::bool(true, "network icon at bottom right"));
    t.insert("show_power", KeySpec::bool(true, "power button on lock screen"));
    t.insert("show_switch_user", KeySpec::bool(true, "Other user button on lock screen"));
    t.insert("idle_minutes", KeySpec::int(10, 0, 720, "lock after N idle minutes (0 = never)"));
    t.insert("signin_idle_seconds", KeySpec::int(60, 10, 600, "return to lock view after N seconds"));
    t
}

fn config_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_LOCKSCREEN_CONFIG") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    app_dir_path(paths::XdgKind::Config, FILES).join("config.json")
}

fn power_config_path() -> PathBuf {
    app_dir_path(paths::XdgKind::Config, "power").join("config.json")
}

fn runtime_lock_dir() -> PathBuf {
    if let Ok(over) = env::var("NFUA_LOCKSCREEN_RUNTIME_DIR") {
        if !over.is_empty() {
            let d = PathBuf::from(over);
            let _ = fs::create_dir_all(&d);
            return d;
        }
    }
    let d = paths::runtime_dir().join("nfua").join(FILES);
    let _ = fs::create_dir_all(&d);
    d
}

fn state_dir() -> PathBuf {
    app_dir_path(paths::XdgKind::State, FILES)
}

fn state_path() -> PathBuf {
    state_dir().join("state.json")
}

fn until_locked_path() -> PathBuf {
    runtime_lock_dir().join("until-locked")
}

fn was_locked_state_path() -> PathBuf {
    state_dir().join("was-locked")
}

fn was_locked_runtime_compat_path() -> PathBuf {
    runtime_lock_dir().join("was-locked")
}

fn has_was_locked() -> bool {
    was_locked_state_path().exists() || was_locked_runtime_compat_path().exists()
}

fn ui_socket_path() -> PathBuf {
    let disp_raw = env::var("DISPLAY").unwrap_or_else(|_| ":0".into());
    let disp = disp_raw
        .split('.')
        .next()
        .unwrap_or(":0")
        .replace('/', "_");
    runtime_lock_dir().join(format!("ui{disp}.sock"))
}

fn socket_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_LOCKSCREEN_SOCKET") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    ipc::socket_path(APP, false)
}

/// Fail-closed wakeup password check: ONLY an explicit `false` in `power/config.json`
/// disables locking before sleep. Missing/corrupt/unreadable/invalid values ALWAYS return `true`.
fn wakeup_password_from_path(p: &Path) -> bool {
    let Ok(txt) = fs::read_to_string(p) else {
        return true;
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&txt) else {
        return true;
    };
    match map.get("wakeup_password") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => {
            !matches!(s.trim().to_ascii_lowercase().as_str(), "false" | "off" | "0" | "no")
        }
        Some(Value::Number(n)) => n.as_i64() != Some(0),
        _ => true,
    }
}

fn wakeup_password_enabled() -> bool {
    wakeup_password_from_path(&power_config_path())
}

fn normalize_power_plan(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "max" | "max-performance" | "max_performance" | "maximum" | "maximum-performance"
        | "ultimate" | "ultimate-performance" => Some("max-performance"),
        "performance" | "high-performance" | "high_performance" => Some("performance"),
        "power-saver" | "power_saver" | "saver" | "powersaver" => Some("power-saver"),
        "balanced" => Some("balanced"),
        _ => None,
    }
}

/// Built-in timeout defaults matching `nfua-power`'s `plan_timeout_defaults`:
/// `(display_off, sleep_after, display_off_battery, sleep_after_battery)` in minutes (`0` = Never).
fn plan_timeout_defaults(plan: &str) -> (i64, i64, i64, i64) {
    match plan {
        "performance" | "max-performance" => (0, 0, 30, 60),
        "power-saver" => (5, 15, 3, 10),
        _ => (10, 30, 5, 15),
    }
}

fn parse_power_timeout(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().map(|x| x.clamp(0, 1440)),
        Value::String(s) => {
            let low = s.trim().to_ascii_lowercase();
            if low == "never" || low == "off" {
                Some(0)
            } else {
                low.parse::<i64>().ok().map(|x| x.clamp(0, 1440))
            }
        }
        _ => None,
    }
}

fn parse_bool_true(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::String(s) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "yes" | "on"
        ),
        Value::Number(n) => n.as_i64().map(|x| x != 0).unwrap_or(false),
        _ => false,
    }
}

fn is_on_battery_in(sys_power_supply: &Path) -> bool {
    let Ok(rd) = fs::read_dir(sys_power_supply) else {
        return false;
    };
    let mut saw_battery = false;
    let mut bat_discharging = false;
    let mut saw_mains = false;
    let mut any_external_online = false;

    for ent in rd.flatten() {
        let p = ent.path();
        let kind = fs::read_to_string(p.join("type"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        match kind.as_str() {
            "battery" => {
                saw_battery = true;
                if fs::read_to_string(p.join("status"))
                    .map(|s| s.trim().eq_ignore_ascii_case("discharging"))
                    .unwrap_or(false)
                {
                    bat_discharging = true;
                }
            }
            "mains" => {
                saw_mains = true;
                if fs::read_to_string(p.join("online"))
                    .map(|s| s.trim() == "1")
                    .unwrap_or(false)
                {
                    any_external_online = true;
                }
            }
            "usb"
                if fs::read_to_string(p.join("online"))
                    .map(|s| s.trim() == "1")
                    .unwrap_or(false) =>
            {
                any_external_online = true;
            }
            _ => {}
        }
    }
    if any_external_online {
        return false;
    }
    if saw_battery && saw_mains {
        return true;
    }
    saw_battery && bat_discharging
}

fn is_on_battery() -> bool {
    is_on_battery_in(Path::new("/sys/class/power_supply"))
}

fn query_active_profile_on_conn(bus: &Connection) -> Option<String> {
    for (dest, path, iface) in [
        (
            "org.freedesktop.UPower.PowerProfiles",
            "/org/freedesktop/UPower/PowerProfiles",
            "org.freedesktop.UPower.PowerProfiles",
        ),
        (
            "net.hadess.PowerProfiles",
            "/net/hadess/PowerProfiles",
            "net.hadess.PowerProfiles",
        ),
    ] {
        if let Ok(reply) = bus.call_method(
            Some(dest),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(iface, "ActiveProfile"),
        ) {
            if let Ok(val) = reply.body().deserialize::<zbus::zvariant::OwnedValue>() {
                if let Ok(s) = String::try_from(val) {
                    if let Some(norm) = normalize_power_plan(&s) {
                        return Some(norm.to_string());
                    }
                }
            }
        }
    }
    None
}

fn query_active_power_plan(bus: Option<&Connection>) -> Option<String> {
    if let Some(c) = bus {
        return query_active_profile_on_conn(c);
    }
    let conn = connect_system_safe(None).ok()?;
    query_active_profile_on_conn(&conn)
}

fn power_suppresses_idle_lock(
    pdata: &Map<String, Value>,
    active_plan: Option<&str>,
    on_battery: bool,
) -> bool {
    if pdata
        .get("presentation_mode")
        .map(parse_bool_true)
        .unwrap_or(false)
    {
        return true;
    }

    let plan = pdata
        .get("plan")
        .and_then(Value::as_str)
        .and_then(normalize_power_plan)
        .or_else(|| active_plan.and_then(normalize_power_plan))
        .unwrap_or("balanced");

    let (def_disp_ac, def_sleep_ac, def_disp_bat, def_sleep_bat) = plan_timeout_defaults(plan);
    let (display_key, sleep_key, def_disp, def_sleep) = if on_battery {
        (
            "display_off_battery",
            "sleep_after_battery",
            def_disp_bat,
            def_sleep_bat,
        )
    } else {
        ("display_off", "sleep_after", def_disp_ac, def_sleep_ac)
    };

    let plan_map = pdata
        .get("plan_timeouts")
        .and_then(Value::as_object)
        .and_then(|pp| pp.get(plan))
        .and_then(Value::as_object);

    let display_off = plan_map
        .and_then(|pm| pm.get(display_key))
        .and_then(parse_power_timeout)
        .or_else(|| pdata.get(display_key).and_then(parse_power_timeout))
        .unwrap_or(def_disp);
    let sleep_after = plan_map
        .and_then(|pm| pm.get(sleep_key))
        .and_then(parse_power_timeout)
        .or_else(|| pdata.get(sleep_key).and_then(parse_power_timeout))
        .unwrap_or(def_sleep);

    display_off == 0 && sleep_after == 0
}

fn idle_minutes_is_explicit(cfg_p: &Path) -> bool {
    config::read(cfg_p).contains_key("idle_minutes")
}

fn effective_idle_minutes_with(
    table: &KeyTable,
    cfg_p: &Path,
    power_cfg_p: &Path,
    active_plan: Option<&str>,
    on_battery: bool,
    live_session: bool,
) -> i64 {
    let raw = config::read(cfg_p);
    if raw.contains_key("idle_minutes") {
        return table
            .effective(&raw)
            .get("idle_minutes")
            .and_then(Value::as_i64)
            .unwrap_or(10);
    }
    if live_session {
        return 0;
    }
    let pdata = config::read(power_cfg_p);
    if power_suppresses_idle_lock(&pdata, active_plan, on_battery) {
        return 0;
    }
    10
}

fn effective_idle_minutes(table: &KeyTable, cfg_p: &Path, bus: Option<&Connection>) -> i64 {
    let raw = config::read(cfg_p);
    if raw.contains_key("idle_minutes") {
        return table
            .effective(&raw)
            .get("idle_minutes")
            .and_then(Value::as_i64)
            .unwrap_or(10);
    }
    let live = is_live_session();
    if live {
        return 0;
    }
    let power_cfg = power_config_path();
    let pdata = config::read(&power_cfg);
    let plan_from_cfg = pdata
        .get("plan")
        .and_then(Value::as_str)
        .and_then(normalize_power_plan);
    let queried_plan = if plan_from_cfg.is_some()
        || pdata
            .get("presentation_mode")
            .map(parse_bool_true)
            .unwrap_or(false)
    {
        None
    } else {
        query_active_power_plan(bus)
    };
    let active_plan = plan_from_cfg.or(queried_plan.as_deref());
    effective_idle_minutes_with(table, cfg_p, &power_cfg, active_plan, is_on_battery(), live)
}

fn effective_settings_map(
    table: &KeyTable,
    cfg_p: &Path,
    bus: Option<&Connection>,
) -> Map<String, Value> {
    let mut raw = config::read(cfg_p);
    if !raw.contains_key("idle_minutes") {
        raw.insert(
            "idle_minutes".into(),
            Value::from(effective_idle_minutes(table, cfg_p, bus)),
        );
    }
    raw
}

fn parse_xset_q_suppresses_idle(output: &str) -> bool {
    let mut section = "";
    let mut ss_timeout: Option<i64> = None;
    let mut dpms_disabled = false;
    let mut dpms_enabled = false;
    let mut dpms_all_zero = false;

    for raw_line in output.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !raw_line.starts_with(char::is_whitespace) {
            if trimmed.starts_with("Screen Saver:") {
                section = "ss";
            } else if trimmed.starts_with("DPMS") {
                section = "dpms";
            } else {
                section = "";
            }
            continue;
        }
        match section {
            "ss" => {
                let tokens: Vec<&str> = trimmed.split_whitespace().collect();
                for pair in tokens.windows(2) {
                    if pair[0] == "timeout:" {
                        if let Ok(n) = pair[1].parse::<i64>() {
                            ss_timeout = Some(n);
                        }
                    }
                }
            }
            "dpms" => {
                if trimmed.eq_ignore_ascii_case("DPMS is Disabled") {
                    dpms_disabled = true;
                } else if trimmed.eq_ignore_ascii_case("DPMS is Enabled") {
                    dpms_enabled = true;
                } else if trimmed.starts_with("Standby:") {
                    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
                    let mut vals = Vec::new();
                    for pair in tokens.windows(2) {
                        if matches!(pair[0], "Standby:" | "Suspend:" | "Off:") {
                            if let Ok(n) = pair[1].parse::<i64>() {
                                vals.push(n);
                            }
                        }
                    }
                    if vals.len() == 3 && vals.iter().all(|&v| v == 0) {
                        dpms_all_zero = true;
                    }
                }
            }
            _ => {}
        }
    }

    ss_timeout == Some(0) && (dpms_disabled || (dpms_enabled && dpms_all_zero))
}

fn xset_suppresses_idle_lock(power_cfg_p: &Path) -> bool {
    if in_hidden_test() && env::var("NFUA_LOCKSCREEN_CHECK_XSET").ok().as_deref() != Some("1") {
        return false;
    }
    let pdata = config::read(power_cfg_p);
    if pdata.get("display_method").and_then(Value::as_str) == Some("brightness") {
        return false;
    }
    let Ok(out) = Command::new("xset")
        .arg("q")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    parse_xset_q_suppresses_idle(&String::from_utf8_lossy(&out.stdout))
}

/// `poll(2)` timeout for the idle-lock loop. X idle time only grows until input resets it,
/// so the earliest moment the idle limit can be reached is `limit - idle_now`: sleep exactly
/// that long instead of waking every 15 s. Once the limit is already reached (locked, or a
/// suppressed lock), fall back to the slow `fallback_ms` re-check.
fn idle_poll_timeout_ms(
    idle_mins: i64,
    idle_unit_ms: u64,
    idle_now_ms: Option<u64>,
    pinned_idle: bool,
    need_sleep_retry: bool,
    fallback_ms: libc::c_int,
) -> libc::c_int {
    const SLACK_MS: u64 = 50;
    // Not pinned: the limit follows the power plan, whose D-Bus changes are not watched.
    const UNPINNED_RECHECK_MS: u64 = 60_000;
    let fallback = fallback_ms.max(1) as u64;
    let mut wait: Option<u64> = None;
    if let Some(idle_now) = idle_now_ms {
        if idle_mins > 0 {
            let limit = (idle_mins as u64).saturating_mul(idle_unit_ms);
            let remaining = limit.saturating_sub(idle_now);
            wait = Some(if remaining == 0 {
                fallback
            } else {
                remaining.saturating_add(SLACK_MS)
            });
        }
        if !pinned_idle {
            wait = Some(wait.map_or(UNPINNED_RECHECK_MS, |w| w.min(UNPINNED_RECHECK_MS)));
        }
    }
    if need_sleep_retry {
        wait = Some(wait.map_or(fallback, |w| w.min(fallback)));
    }
    match wait {
        Some(ms) => ms.min(libc::c_int::MAX as u64) as libc::c_int,
        None => -1,
    }
}

fn is_test_lock_mode() -> bool {
    env::var("NFUA_LOCKSCREEN_TEST_LOCK").ok().as_deref() == Some("1")
}

fn lock_marker_is_up_in(dir: &Path, locker_pid: Option<u32>) -> bool {
    let uid = paths::effective_uid();
    if let Some(pid) = locker_pid {
        if proc_alive(pid) && dir.join(format!("locked-{pid}")).exists() {
            return true;
        }
    }
    // Check live owned `locked-<pid>` marker via shared fail-closed lockwatch check
    if lockwatch::dir_has_live_marker(dir, uid) {
        return true;
    }
    // Compatibility fallback: plain `locked` file containing a live PID (used by lightweight test mocks)
    let legacy_marker = dir.join("locked");
    if let Ok(txt) = fs::read_to_string(&legacy_marker) {
        if let Ok(pid) = txt.trim().parse::<u32>() {
            return proc_alive(pid);
        }
    }
    false
}

fn write_state_patch(patch: Map<String, Value>) {
    // Best-effort: never block locking on full disk / read-only state dir
    let _ = config::merge_write(&state_path(), &patch, &[], true);
}

enum ProbeSlot {
    Uninit,
    Available(XGrabProbe),
    Unavailable,
}

#[derive(Clone, Debug)]
struct ScreenSaverInhibit {
    sender: Option<String>,
    _application: String,
    _reason: String,
}

#[derive(Default)]
struct ScreenSaverInhibitTable {
    next_cookie: u32,
    entries: HashMap<u32, ScreenSaverInhibit>,
}

impl ScreenSaverInhibitTable {
    const MAX_ENTRIES: usize = 256;

    fn add(&mut self, sender: Option<String>, application: String, reason: String) -> u32 {
        if self.entries.len() >= Self::MAX_ENTRIES {
            if let Some(&oldest) = self.entries.keys().min() {
                self.entries.remove(&oldest);
            }
        }
        loop {
            self.next_cookie = self.next_cookie.wrapping_add(1);
            if self.next_cookie != 0 && !self.entries.contains_key(&self.next_cookie) {
                let cookie = self.next_cookie;
                self.entries.insert(
                    cookie,
                    ScreenSaverInhibit {
                        sender,
                        _application: application,
                        _reason: reason,
                    },
                );
                return cookie;
            }
        }
    }

    fn remove(&mut self, cookie: u32, caller_sender: Option<&str>) -> bool {
        let Some(entry) = self.entries.get(&cookie) else {
            return false;
        };
        if let (Some(owner), Some(caller)) = (entry.sender.as_deref(), caller_sender) {
            if owner != caller {
                return false;
            }
        }
        self.entries.remove(&cookie);
        true
    }
}

struct LockCoordinator {
    started: Instant,
    session_path: Mutex<Option<String>>,
    sleep_fd: Mutex<Option<ZOwnedFd>>,
    sleep_wait: Mutex<f64>,
    probe: Mutex<ProbeSlot>,
    sleeping: AtomicBool,
    sleep_missed: AtomicBool,
    lock_triggers: AtomicU64,
    unlock_triggers: AtomicU64,
    locked_since: Mutex<Option<Instant>>,
    screensaver_inhibits: Mutex<ScreenSaverInhibitTable>,
    last_reason: Mutex<String>,
    last_error: Mutex<Option<String>>,
}

impl LockCoordinator {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            session_path: Mutex::new(None),
            sleep_fd: Mutex::new(None),
            sleep_wait: Mutex::new(SLEEP_WAIT_DEFAULT),
            probe: Mutex::new(ProbeSlot::Uninit),
            sleeping: AtomicBool::new(false),
            sleep_missed: AtomicBool::new(false),
            lock_triggers: AtomicU64::new(0),
            unlock_triggers: AtomicU64::new(0),
            locked_since: Mutex::new(None),
            screensaver_inhibits: Mutex::new(ScreenSaverInhibitTable::default()),
            last_reason: Mutex::new(String::new()),
            last_error: Mutex::new(None),
        }
    }

    fn record_error(&self, msg: &str) {
        let stamped = format!("{} {msg}", format_local_datetime());
        *self
            .last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(stamped.clone());
        let mut patch = Map::new();
        patch.insert("last_error".into(), json!(stamped));
        write_state_patch(patch);
    }

    /// Fail-closed lock verification (mirrors `lockscreen/main.py:lock_verified`):
    /// 1. Live `locked-<pid>` marker (or test `locked` PID marker) exists.
    /// 2. If `xsecurelock_pid` is recorded in `state.json`, that PID is alive.
    /// 3. If X11 is reachable (and not skipped by `NFUA_LOCKSCREEN_TEST_LOCK=1` without
    ///    `NFUA_LOCKSCREEN_PROBE_GRABS=1`), BOTH keyboard and pointer grabs MUST be held
    ///    by another client (`AlreadyGrabbed` / `GrabFrozen`).
    fn lock_verified(&self) -> bool {
        let lp = ipc::lock_pid(&format!("{APP}-locker"));
        if !lock_marker_is_up_in(&runtime_lock_dir(), lp) {
            return false;
        }
        let st = config::read(&state_path());
        if let Some(xpid) = st.get("xsecurelock_pid").and_then(Value::as_u64) {
            if xpid == 0 || !proc_alive(xpid as u32) {
                return false;
            }
        }
        let want_probe = !is_test_lock_mode()
            || env::var("NFUA_LOCKSCREEN_PROBE_GRABS").ok().as_deref() == Some("1");
        if want_probe {
            let mut slot = self.probe.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(*slot, ProbeSlot::Uninit) {
                *slot = match XGrabProbe::open() {
                    Some(p) => ProbeSlot::Available(p),
                    None => ProbeSlot::Unavailable,
                };
            }
            if let ProbeSlot::Available(ref probe) = *slot {
                let (kbd, ptr) = probe.held();
                return kbd && ptr;
            }
        }
        true
    }

    /// Mirrors `lockscreen/main.py:ui_ready`: checks that `ui-state.json` names a live
    /// `lockui` descendant of `xsecurelock_pid` and the UI socket exists.
    fn ui_ready(&self) -> bool {
        let st = config::read(&state_path());
        let Some(xpid) = st.get("xsecurelock_pid").and_then(Value::as_u64) else {
            // In lightweight test mocks without xsecurelock_pid, lock_verified() suffices.
            return is_test_lock_mode();
        };
        let ui_state_p = runtime_lock_dir().join("ui-state.json");
        let ui_st = config::read(&ui_state_p);
        let Some(upid) = ui_st.get("pid").and_then(Value::as_u64) else {
            return false;
        };
        let upid32 = upid as u32;
        if !proc_alive(upid32) || !proc_cmdline_contains(upid32, "lockui") {
            return false;
        }
        proc_descends(upid32, xpid as u32, 6) && ui_socket_path().exists()
    }

    /// Mirrors `lockscreen/main.py:end_ineffective_lock`: if a lock marker exists
    /// after wake yet grabs are not held, terminate `xsecurelock` (verified by basename)
    /// so the lock runner immediately relocks.
    fn end_ineffective_lock(&self) -> bool {
        let lp = ipc::lock_pid(&format!("{APP}-locker"));
        if !lock_marker_is_up_in(&runtime_lock_dir(), lp) || self.lock_verified() {
            return false;
        }
        let st = config::read(&state_path());
        let Some(xpid) = st.get("xsecurelock_pid").and_then(Value::as_u64) else {
            return false;
        };
        let xpid32 = xpid as u32;
        if xpid32 <= 1 || !proc_argv_basename_is(xpid32, "xsecurelock", 2) {
            return false;
        }
        // SAFETY: Sending SIGTERM only to verified `xsecurelock` PID recorded by our runner.
        unsafe { libc::kill(xpid32 as libc::pid_t, libc::SIGTERM) == 0 }
    }

    fn trigger_lock(&self, reason: &str, must: bool) -> bool {
        self.lock_triggers.fetch_add(1, Ordering::Relaxed);
        {
            let mut since = self.locked_since.lock().unwrap_or_else(|e| e.into_inner());
            if since.is_none() {
                *since = Some(Instant::now());
            }
        }
        *self
            .last_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = reason.to_string();
        if must {
            let _ = fs::write(
                until_locked_path(),
                format!("{}\n", format_local_datetime()),
            );
        }
        let mut patch = Map::new();
        patch.insert("last_lock".into(), json!(format_local_datetime()));
        patch.insert("last_lock_reason".into(), json!(reason));
        write_state_patch(patch);

        let sp = self
            .session_path
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        // Injectable locker command for isolated tests (NEVER touches real xsecurelock in tests!)
        if paths::in_test() {
            if let Ok(cmd_str) = env::var("NFUA_LOCKSCREEN_LOCKER_CMD") {
                if !cmd_str.trim().is_empty() {
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args(["-c", &cmd_str])
                        .env("NFUA_LOCKSCREEN_LOCK_REASON", reason)
                        .env("NFUA_LOCKSCREEN_MUST_LOCK", if must { "1" } else { "0" })
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    if let Some(ref s) = sp {
                        cmd.env("NFUA_LOCKSCREEN_SESSION_PATH", s);
                    }
                    return paths::spawn_reaped(&mut cmd).is_ok();
                }
            }
        }
        if in_hidden_test() {
            // In hidden test mode without an injectable locker command, refuse touching live screen.
            self.record_error("test mode without NFUA_LOCKSCREEN_LOCKER_CMD");
            return false;
        }
        let mut cmd = paths::applet_command("nfua-lockscreen");
        cmd.arg("--run-locker")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(ref s) = sp {
            cmd.env("NFUA_LOCKSCREEN_SESSION_PATH", s);
        }
        paths::spawn_reaped(&mut cmd).is_ok()
    }

    fn trigger_unlock(&self, reason: &str) {
        self.unlock_triggers.fetch_add(1, Ordering::Relaxed);
        *self.locked_since.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(pid) = ipc::lock_pid(&format!("{APP}-locker")) {
            // SAFETY: Sending SIGUSR2 to our own locker runner process.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGUSR2);
            }
        }
        let mut patch = Map::new();
        patch.insert("last_unlock".into(), json!(format_local_datetime()));
        patch.insert("last_unlock_by".into(), json!(reason));
        write_state_patch(patch);
    }

    fn active_lock_seconds(&self) -> u32 {
        if !self.lock_verified() {
            *self.locked_since.lock().unwrap_or_else(|e| e.into_inner()) = None;
            return 0;
        }
        self.locked_since
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map(|t| t.elapsed().as_secs().min(u32::MAX as u64) as u32)
            .unwrap_or(0)
    }

    fn has_active_screensaver_inhibitor(&self, session_bus: Option<&Connection>) -> bool {
        let senders_to_check: Vec<(u32, String)> = {
            let tbl = self
                .screensaver_inhibits
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if tbl.entries.is_empty() {
                return false;
            }
            tbl.entries
                .iter()
                .filter_map(|(&cookie, e)| e.sender.clone().map(|s| (cookie, s)))
                .collect()
        };
        if let Some(bus) = session_bus {
            let mut dead_cookies = Vec::new();
            for (cookie, sender) in senders_to_check {
                if let Ok(rep) = bus.call_method(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    Some("org.freedesktop.DBus"),
                    "NameHasOwner",
                    &(sender,),
                ) {
                    if let Ok(false) = rep.body().deserialize::<bool>() {
                        dead_cookies.push(cookie);
                    }
                }
            }
            if !dead_cookies.is_empty() {
                let mut tbl = self
                    .screensaver_inhibits
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                for c in dead_cookies {
                    tbl.entries.remove(&c);
                }
            }
        }
        !self
            .screensaver_inhibits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .is_empty()
    }

    fn take_sleep_inhibitor(&self, bus: &Connection) {
        let mut guard = self.sleep_fd.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return;
        }
        match bus.call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "Inhibit",
            &("sleep", APP, SLEEP_WHY, "delay"),
        ) {
            Ok(reply) => {
                if let Ok(fd) = reply.body().deserialize::<ZOwnedFd>() {
                    *guard = Some(fd);
                }
            }
            Err(e) => {
                drop(guard);
                self.record_error(&format!("sleep delay inhibitor unavailable: {e}"));
            }
        }
    }

    fn release_sleep_inhibitor(&self) {
        let mut g = self.sleep_fd.lock().unwrap_or_else(|e| e.into_inner());
        *g = None; // Drops OwnedFd -> closes fd immediately
    }

    fn handle_prepare_sleep(&self, going: bool, bus: &Connection) {
        self.sleeping.store(going, Ordering::SeqCst);
        if !going {
            self.release_sleep_inhibitor();
            if self.sleep_missed.swap(false, Ordering::SeqCst) && wakeup_password_enabled() {
                self.end_ineffective_lock();
                self.trigger_lock("after waking (lock was not up before sleep)", true);
            }
            self.take_sleep_inhibitor(bus);
            return;
        }
        self.sleep_missed.store(false, Ordering::SeqCst);
        if !wakeup_password_enabled() {
            self.release_sleep_inhibitor();
            return;
        }
        if self.lock_verified() {
            self.release_sleep_inhibitor();
            return;
        }
        self.trigger_lock("before sleep", true);
        let has_fd = self
            .sleep_fd
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if !has_fd {
            self.sleep_missed.store(!self.lock_verified(), Ordering::SeqCst);
            return;
        }
        let budget = *self.sleep_wait.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + Duration::from_secs_f64(budget);
        while Instant::now() < deadline {
            if self.lock_verified() && self.ui_ready() {
                self.release_sleep_inhibitor();
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        if self.lock_verified() {
            // Lock itself is verified up (only UI picture still starting): NOT sleep_missed!
            self.release_sleep_inhibitor();
            return;
        }
        // Deadline hit without verified lock: fail-closed loud warning + retry on wake
        self.sleep_missed.store(true, Ordering::SeqCst);
        let msg = format!(
            "NOT LOCKED before sleep after {budget:.1}s; until-locked remains armed and will retry on wake"
        );
        self.record_error(&msg);
        if !in_hidden_test() {
            nfua_common_rs::i18n::reload_active_locale();
            let title = nfua_common_rs::i18n::tr("Lock screen");
            let _ = send_notification(
                title,
                "system-lock-screen",
                title,
                nfua_common_rs::i18n::tr("The PC went to sleep NOT locked: another program held the keyboard or mouse. It locks as soon as it can."),
                true,
                &[],
                Some(APP),
            );
        }
        self.release_sleep_inhibitor();
    }

    fn status_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        let st = config::read(&state_path());
        let lp = ipc::lock_pid(&format!("{APP}-locker"));
        m.insert("version".into(), json!(VERSION));
        m.insert("locked".into(), json!(self.lock_verified() || lp.is_some()));
        m.insert("locker_pid".into(), json!(lp));
        m.insert(
            "sleep_inhibitor_held".into(),
            json!(self
                .sleep_fd
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()),
        );
        m.insert("sleep_missed".into(), json!(self.sleep_missed.load(Ordering::SeqCst)));
        m.insert(
            "session_path".into(),
            json!(self
                .session_path
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()),
        );
        m.insert(
            "lock_triggers".into(),
            json!(self.lock_triggers.load(Ordering::Relaxed)),
        );
        m.insert(
            "unlock_triggers".into(),
            json!(self.unlock_triggers.load(Ordering::Relaxed)),
        );
        m.insert(
            "last_lock_reason".into(),
            json!(self
                .last_reason
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()),
        );
        m.insert("last_lock".into(), st.get("last_lock").cloned().unwrap_or(Value::Null));
        m.insert("last_unlock".into(), st.get("last_unlock").cloned().unwrap_or(Value::Null));
        m.insert(
            "last_unlock_by".into(),
            st.get("last_unlock_by").cloned().unwrap_or(Value::Null),
        );
        m.insert(
            "last_error".into(),
            self.last_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .map(Value::String)
                .or_else(|| st.get("last_error").cloned())
                .unwrap_or(Value::Null),
        );
        m.insert("lock_before_sleep".into(), json!(wakeup_password_enabled()));
        m.insert(
            "screensaver_inhibitors".into(),
            json!(self
                .screensaver_inhibits
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entries
                .len()),
        );
        m.insert(
            "lock_before_sleep_from".into(),
            json!(power_config_path().to_string_lossy()),
        );
        m.insert("config_file".into(), json!(config_path().to_string_lossy()));
        m.insert("uptime_s".into(), json!(self.started.elapsed().as_secs()));
        m
    }
}

struct LockScreenIface {
    coord: Arc<LockCoordinator>,
}

#[interface(name = "io.github.nfuaos.LockScreen")]
impl LockScreenIface {
    fn lock(&self) -> bool {
        self.coord.trigger_lock("dbus Lock", false)
    }

    fn get_locked(&self) -> bool {
        self.coord.lock_verified()
    }
}

struct ScreenSaverIface {
    coord: Arc<LockCoordinator>,
}

#[interface(name = "org.freedesktop.ScreenSaver")]
impl ScreenSaverIface {
    #[zbus(name = "Lock")]
    fn lock(&self) {
        let _ = self.coord.trigger_lock("screensaver Lock", false);
    }

    #[zbus(name = "GetActive")]
    fn get_active(&self) -> bool {
        self.coord.lock_verified()
    }

    #[zbus(name = "GetActiveTime")]
    fn get_active_time(&self) -> u32 {
        self.coord.active_lock_seconds()
    }

    #[zbus(name = "SetActive")]
    fn set_active(&self, state: bool) -> bool {
        if state {
            self.coord.trigger_lock("screensaver SetActive", false)
        } else {
            // Fail-closed: ScreenSaver SetActive(false) must never unlock an active lock.
            false
        }
    }

    #[zbus(name = "SimulateUserActivity")]
    fn simulate_user_activity(&self) {}

    #[zbus(name = "Inhibit")]
    fn inhibit(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        application_name: String,
        reason_for_inhibit: String,
    ) -> u32 {
        let sender = hdr.sender().map(|s| s.as_str().to_string());
        self.coord
            .screensaver_inhibits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .add(sender, application_name, reason_for_inhibit)
    }

    #[zbus(name = "UnInhibit")]
    fn un_inhibit(&self, #[zbus(header)] hdr: zbus::message::Header<'_>, cookie: u32) {
        let sender = hdr.sender().map(|s| s.as_str());
        let _ = self
            .coord
            .screensaver_inhibits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(cookie, sender);
    }
}

fn is_our_session_signal(expected_path: Option<&str>, sig_path: &str) -> bool {
    match expected_path {
        Some(exp) if !exp.is_empty() => exp == sig_path,
        _ => false, // Fail-closed: never accept Session.Unlock without a known session path!
    }
}

/// Fail-closed validation of `org.freedesktop.login1` D-Bus signals:
/// - Must have a resolved unique owner for `org.freedesktop.login1`
/// - Signal `sender` must match that exact unique bus owner
/// - When `expected_session` is `Some` (for `Session.Lock`/`Session.Unlock`), the
///   session path must be non-empty and match `sig_path` verbatim.
fn is_trusted_logind_signal(
    expected_owner: Option<&str>,
    msg_sender: Option<&str>,
    expected_session: Option<&str>,
    sig_path: Option<&str>,
) -> bool {
    let Some(owner) = expected_owner.filter(|s| !s.is_empty()) else {
        return false;
    };
    if msg_sender != Some(owner) {
        return false;
    }
    match expected_session {
        Some(exp) => is_our_session_signal(Some(exp), sig_path.unwrap_or("")),
        None => true,
    }
}

fn query_name_owner(bus: &Connection, name: &str) -> Option<String> {
    bus.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "GetNameOwner",
        &(name,),
    )
    .ok()
    .and_then(|m| m.body().deserialize::<String>().ok())
    .filter(|s| !s.is_empty())
}

fn spawn_logind_listener(coord: Arc<LockCoordinator>) -> Option<Connection> {
    let Ok(bus) = connect_system_safe(Some("NFUA_LOCKSCREEN_LOGIND_BUS")) else {
        coord.record_error("logind bus not reachable");
        return None;
    };

    // Resolve session path via XDG_SESSION_ID, falling back to GetSessionByPID
    let mut session_path: Option<OwnedObjectPath> = env::var("XDG_SESSION_ID")
        .ok()
        .filter(|s| !s.is_empty())
        .and_then(|sid| {
            bus.call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "GetSession",
                &(sid,),
            )
            .ok()
            .and_then(|m| m.body().deserialize::<OwnedObjectPath>().ok())
        });
    if session_path.is_none() {
        session_path = bus
            .call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "GetSessionByPID",
                &(std::process::id(),),
            )
            .ok()
            .and_then(|m| m.body().deserialize::<OwnedObjectPath>().ok());
    }

    if let Some(ref sp) = session_path {
        *coord
            .session_path
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(sp.to_string());
    }

    // Read InhibitDelayMaxUSec budget if offered
    if let Ok(rep) = bus.call_method(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1",
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &("org.freedesktop.login1.Manager", "InhibitDelayMaxUSec"),
    ) {
        if let Ok(val) = rep.body().deserialize::<zbus::zvariant::OwnedValue>() {
            if let Ok(usec) = u64::try_from(&val) {
                let budget = ((usec as f64 / 1e6) - 0.5).clamp(0.5, SLEEP_WAIT_MAX);
                *coord.sleep_wait.lock().unwrap_or_else(|e| e.into_inner()) = budget;
            }
        }
    }

    coord.take_sleep_inhibitor(&bus);

    let b_ret = bus.clone();
    // Subscribe to Session.Lock, Session.Unlock, Manager.PrepareForSleep, and NameOwnerChanged
    let b_listen = bus;
    // Pin logind signals to `.sender("org.freedesktop.login1")` AND verify the unique bus owner
    // in-process so no peer on the system bus can forge Session.Unlock or PrepareForSleep.
    const LOGIND_DEST: &str = "org.freedesktop.login1";
    const SESSION_IFACE: &str = "org.freedesktop.login1.Session";
    let our_path = session_path.as_ref().map(|p| p.to_string());
    let rules = vec![
        name_owner_rule(LOGIND_DEST),
        signal_rule(Some(LOGIND_DEST), SESSION_IFACE, "Lock", our_path.as_deref(), None),
        signal_rule(Some(LOGIND_DEST), SESSION_IFACE, "Unlock", our_path.as_deref(), None),
        signal_rule(Some(LOGIND_DEST), "org.freedesktop.login1.Manager", "PrepareForSleep", None, None),
    ];
    let Some(signals) = spawn_signal_fanin(&b_listen, rules, "nfua-lockscreend") else {
        coord.record_error("logind signal subscription failed");
        return Some(b_ret);
    };
    let mut login1_owner = query_name_owner(&b_listen, LOGIND_DEST);
    thread::spawn(move || {
        for msg in signals {
            let hdr = msg.header();
            let member = hdr.member().map(|m| m.as_str()).unwrap_or("");
            let iface = hdr.interface().map(|i| i.as_str()).unwrap_or("");
            let path = hdr.path().map(|p| p.as_str()).unwrap_or("");
            let sender = hdr.sender().map(|s| s.as_str());

            match (iface, member) {
                ("org.freedesktop.DBus", "NameOwnerChanged") => {
                    if sender != Some("org.freedesktop.DBus") {
                        continue;
                    }
                    if let Ok((name, _old, new_owner)) =
                        msg.body().deserialize::<(String, String, String)>()
                    {
                        if name == LOGIND_DEST {
                            login1_owner = if new_owner.is_empty() {
                                None
                            } else {
                                Some(new_owner.clone())
                            };
                            if !new_owner.is_empty() {
                                coord.release_sleep_inhibitor();
                                if !coord.sleeping.load(Ordering::SeqCst) {
                                    coord.take_sleep_inhibitor(&b_listen);
                                }
                            }
                        }
                    }
                }
                ("org.freedesktop.login1.Session", "Lock") => {
                    let expected = coord
                        .session_path
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if is_trusted_logind_signal(
                        login1_owner.as_deref(),
                        sender,
                        Some(expected.as_deref().unwrap_or("")),
                        Some(path),
                    ) {
                        coord.trigger_lock("logind Lock", false);
                    }
                }
                ("org.freedesktop.login1.Session", "Unlock") => {
                    let expected = coord
                        .session_path
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if is_trusted_logind_signal(
                        login1_owner.as_deref(),
                        sender,
                        Some(expected.as_deref().unwrap_or("")),
                        Some(path),
                    ) {
                        coord.trigger_unlock("logind Unlock");
                    }
                }
                ("org.freedesktop.login1.Manager", "PrepareForSleep")
                    if is_trusted_logind_signal(login1_owner.as_deref(), sender, None, None) =>
                {
                    if let Ok(going) = msg.body().deserialize::<bool>() {
                        coord.handle_prepare_sleep(going, &b_listen);
                    }
                }
                _ => {}
            }
        }
    });
    Some(b_ret)
}

fn run_daemon() -> i32 {
    if is_live_session() {
        eprintln!("{APP}: live session is never locked (--daemon exits 0)");
        return 0;
    }
    let _lock = match InstanceLock::acquire_app(APP) {
        Ok(Some(l)) => l,
        Ok(None) => {
            eprintln!("{APP}: the daemon already runs");
            return 1;
        }
        Err(e) => {
            eprintln!("{APP}: lock error: {e}");
            return 1;
        }
    };

    let sig_pipe = match SignalPipe::install(true) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{APP}: signal pipe failed: {e}");
            return 1;
        }
    };

    let coord = Arc::new(LockCoordinator::new());

    // Fail-closed startup recovery: if `was-locked` marker exists (state dir or runtime compat),
    // lock immediately in must-lock mode!
    if has_was_locked() {
        coord.trigger_lock("was-locked on startup", true);
    }

    // Export `io.github.nfuaos.LockScreen` + `org.freedesktop.ScreenSaver` on session bus if reachable
    let _session_dbus = crate::session_bus_builder()
        .and_then(|b| b.name(DBUS_NAME))
        .map(|b| b.allow_name_replacements(false).replace_existing_names(false))
        .and_then(|b| {
            b.serve_at(
                DBUS_PATH,
                LockScreenIface {
                    coord: Arc::clone(&coord),
                },
            )
        })
        .and_then(|b| {
            b.serve_at(
                SCREENSAVER_DBUS_PATH,
                ScreenSaverIface {
                    coord: Arc::clone(&coord),
                },
            )
        })
        .and_then(|b| {
            b.serve_at(
                SCREENSAVER_ALT_PATH,
                ScreenSaverIface {
                    coord: Arc::clone(&coord),
                },
            )
        })
        .and_then(|b| b.build())
        .ok()
        .inspect(|conn| {
            let flags = zbus::fdo::RequestNameFlags::DoNotQueue.into();
            let _ = conn.request_name_with_flags(SCREENSAVER_DBUS_NAME, flags);
        });

    let logind_bus = spawn_logind_listener(Arc::clone(&coord));

    let sock_path = socket_path();
    let mut server = match LineServer::bind(&sock_path) {
        Ok(Some(s)) => s,
        Ok(None) => {
            eprintln!("{APP}: socket already served at {}", sock_path.display());
            return 0;
        }
        Err(e) => {
            eprintln!("{APP}: failed to bind socket {}: {e}", sock_path.display());
            return 1;
        }
    };

    let table = key_table();
    let cfg_path = config_path();
    let power_cfg_path = power_config_path();
    let mut cfg_watcher = FileWatcher::new(&[cfg_path.clone(), power_cfg_path.clone()]).ok();
    let xss = XssIdleProbe::open();
    let test_idle_secs = is_test_lock_mode()
        && env::var("NFUA_LOCKSCREEN_IDLE_SECONDS").ok().is_some();
    let idle_unit_ms: u64 = if test_idle_secs { 1_000 } else { 60_000 };
    let poll_timeout_ms: libc::c_int = if test_idle_secs { 1_000 } else { 15_000 };

    let mut quit = false;
    while !quit && !sig_pipe.terminated() {
        let mut pfds = vec![libc::pollfd {
            fd: sig_pipe.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        push_server_fds(&mut pfds, &server);
        let watcher_idx = cfg_watcher.as_ref().map(|w| {
            let idx = pfds.len();
            pfds.push(libc::pollfd {
                fd: w.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            idx
        });

        let pinned_idle = idle_minutes_is_explicit(&cfg_path);
        let idle_mins = effective_idle_minutes(&table, &cfg_path, logind_bus.as_ref());
        let need_sleep_retry = logind_bus.is_some()
            && !coord.sleeping.load(Ordering::SeqCst)
            && coord
                .sleep_fd
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none();
        let timeout = idle_poll_timeout_ms(
            idle_mins,
            idle_unit_ms,
            xss.as_ref().map(XssIdleProbe::idle_ms),
            pinned_idle,
            need_sleep_retry,
            poll_timeout_ms,
        );

        // SAFETY: Valid `pollfd` array.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout) };
        if rc < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        if pfds[0].revents & libc::POLLIN != 0 {
            sig_pipe.drain();
            if sig_pipe.take_usr1() {
                coord.trigger_lock("--lock (SIGUSR1)", false);
            }
            if sig_pipe.terminated() {
                break;
            }
        }

        if let Some(idx) = watcher_idx {
            if pfds[idx].revents & libc::POLLIN != 0 {
                if let Some(ref mut w) = cfg_watcher {
                    let _ = w.drain_changes();
                }
            }
        }

        server.poll_once(|line, _pid| {
            if line == "PING" {
                return None;
            }
            if line == "QUIT" {
                quit = true;
                return Some("OK".into());
            }
            if line == "LOCK" {
                let ok = coord.trigger_lock("socket LOCK", false);
                return Some(if ok { "OK".into() } else { "ERR lock failed".into() });
            }
            if let Some(reply) = cli::serve_hook(
                line,
                &table,
                || effective_settings_map(&table, &cfg_path, logind_bus.as_ref()),
                |k, v| {
                    let mut delta = Map::new();
                    delta.insert(k.to_string(), v);
                    config::merge_write(&cfg_path, &delta, &[], true)
                        .map(|_| ())
                        .map_err(|e| format!("write failed: {e}"))
                },
                || coord.status_map(),
            ) {
                return Some(reply);
            }
            Some("ERR unknown command".into())
        });

        // Re-attempt sleep delay inhibitor if previously missed (e.g. logind restart)
        if let Some(ref b) = logind_bus {
            if !coord.sleeping.load(Ordering::SeqCst)
                && coord
                    .sleep_fd
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_none()
            {
                coord.take_sleep_inhibitor(b);
            }
        }

        if let Some(ref probe) = xss {
            let fresh_pinned = idle_minutes_is_explicit(&cfg_path);
            let fresh_idle_mins = effective_idle_minutes(&table, &cfg_path, logind_bus.as_ref());
            if fresh_idle_mins > 0
                && !coord.lock_verified()
                && probe.idle_ms() >= (fresh_idle_mins as u64) * idle_unit_ms
            {
                let xset_suppressed = !fresh_pinned && xset_suppresses_idle_lock(&power_cfg_path);
                let ss_inhibited = coord.has_active_screensaver_inhibitor(_session_dbus.as_ref());
                if !xset_suppressed && !ss_inhibited {
                    coord.trigger_lock(&format!("idle {fresh_idle_mins} min"), true);
                }
            }
        }
    }

    coord.release_sleep_inhibitor();
    drop(server);
    0
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let table = key_table();
    let cfg_path = config_path();
    let sock_path = socket_path();

    let rc = match args.first().map(String::as_str) {
        None | Some("--help" | "-h") => {
            println!("{HELP}");
            if args.is_empty() { 2 } else { 0 }
        }
        Some("--version") => {
            println!("{VERSION}");
            0
        }
        Some("--daemon") => run_daemon(),
        Some("--quit") => {
            let _ = ipc::ask(&sock_path, "QUIT", Duration::from_secs(2));
            0
        }
        Some("--lock") => {
            if is_live_session() {
                0
            } else if let Some(pid) = ipc::lock_pid(APP) {
                // SAFETY: Signaling our own lock daemon PID.
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGUSR1);
                }
                0
            } else {
                eprintln!("{APP}: daemon not running");
                1
            }
        }
        Some(a) if cli::HOOKS.contains(&a) => {
            let mut stdout = io::stdout();
            let mut stderr = io::stderr();
            cli::run_hooks(
                &args,
                APP,
                &table,
                Some(&sock_path),
                &cfg_path,
                true,
                || {
                    let mut m = Map::new();
                    m.insert("version".into(), json!(VERSION));
                    m.insert(
                        "locked".into(),
                        json!(lock_marker_is_up_in(
                            &runtime_lock_dir(),
                            ipc::lock_pid(&format!("{APP}-locker"))
                        )),
                    );
                    m.insert("lock_before_sleep".into(), json!(wakeup_password_enabled()));
                    m.insert("screensaver_inhibitors".into(), json!(0));
                    m.insert(
                        "lock_before_sleep_from".into(),
                        json!(power_config_path().to_string_lossy()),
                    );
                    m.insert("config_file".into(), json!(cfg_path.to_string_lossy()));
                    m
                },
                || ipc::lock_pid(APP),
                &mut stdout,
                &mut stderr,
            )
            .unwrap_or(2)
        }
        Some(other) => {
            eprintln!("{APP}: unknown argument {other} (see --help)");
            2
        }
    };
    std::process::exit(rc);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wakeup_password_fail_closed() {
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-lock-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Missing file -> fail closed (true)
        assert!(wakeup_password_from_path(&dir.join("missing.json")));

        // Corrupt JSON -> fail closed (true)
        let bad = dir.join("bad.json");
        fs::write(&bad, "{not json").unwrap();
        assert!(wakeup_password_from_path(&bad));

        // Missing key -> fail closed (true)
        let empty = dir.join("empty.json");
        fs::write(&empty, "{}").unwrap();
        assert!(wakeup_password_from_path(&empty));

        // Invalid type -> fail closed (true)
        let wrong = dir.join("wrong.json");
        fs::write(&wrong, r#"{"wakeup_password": [1,2]}"#).unwrap();
        assert!(wakeup_password_from_path(&wrong));

        // Explicit false -> false
        let off = dir.join("off.json");
        fs::write(&off, r#"{"wakeup_password": false}"#).unwrap();
        assert!(!wakeup_password_from_path(&off));

        // Explicit true -> true
        let on = dir.join("on.json");
        fs::write(&on, r#"{"wakeup_password": true}"#).unwrap();
        assert!(wakeup_password_from_path(&on));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_session_signal_filtering_fail_closed() {
        assert!(!is_our_session_signal(None, "/org/freedesktop/login1/session/_1"));
        assert!(!is_our_session_signal(Some(""), "/org/freedesktop/login1/session/_1"));
        assert!(!is_our_session_signal(
            Some("/org/freedesktop/login1/session/_1"),
            "/org/freedesktop/login1/session/_2"
        ));
        assert!(is_our_session_signal(
            Some("/org/freedesktop/login1/session/_1"),
            "/org/freedesktop/login1/session/_1"
        ));
    }

    #[test]
    fn test_lock_marker_verification() {
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-lock-mk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        assert!(!lock_marker_is_up_in(&dir, None));
        let me = std::process::id();
        fs::write(dir.join(format!("locked-{me}")), "1").unwrap();
        assert!(lock_marker_is_up_in(&dir, Some(me)));
        assert!(lock_marker_is_up_in(&dir, None));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_effective_idle_minutes_respects_explicit_and_power_never() {
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-lockd-idle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let table = key_table();
        let lock_cfg = dir.join("lockscreen.json");
        let power_cfg = dir.join("power.json");

        // 1. Explicit lockscreen/config.json "idle_minutes": 15 ALWAYS wins over Power = Never
        fs::write(&lock_cfg, r#"{"idle_minutes": 15}"#).unwrap();
        fs::write(
            &power_cfg,
            r#"{"display_off": 0, "sleep_after": 0, "presentation_mode": true}"#,
        )
        .unwrap();
        assert_eq!(
            effective_idle_minutes_with(&table, &lock_cfg, &power_cfg, Some("performance"), false, false),
            15
        );

        // Explicit "idle_minutes": 0 ALWAYS wins even when Power has active timeouts
        fs::write(&lock_cfg, r#"{"idle_minutes": 0}"#).unwrap();
        fs::write(&power_cfg, r#"{"display_off": 10, "sleep_after": 30}"#).unwrap();
        assert_eq!(
            effective_idle_minutes_with(&table, &lock_cfg, &power_cfg, Some("balanced"), false, false),
            0
        );

        // 2. No explicit idle_minutes + power/config.json with display=0 & sleep=0 (Never) -> 0
        fs::write(&lock_cfg, r#"{"clock_24h": true}"#).unwrap();
        fs::write(&power_cfg, r#"{"display_off": 0, "sleep_after": 0}"#).unwrap();
        assert_eq!(
            effective_idle_minutes_with(&table, &lock_cfg, &power_cfg, Some("balanced"), false, false),
            0
        );

        // Per-plan timeouts under plan_timeouts.performance override stale top-level timeouts
        fs::write(
            &power_cfg,
            r#"{"display_off": 10, "sleep_after": 30, "plan_timeouts": {"performance": {"display_off": 0, "sleep_after": 0}}}"#,
        )
        .unwrap();
        assert_eq!(
            effective_idle_minutes_with(&table, &lock_cfg, &power_cfg, Some("performance"), false, false),
            0
        );

        // High Performance with empty power config defaults to (0, 0) on AC -> 0,
        // and (30, 60) on battery -> default 10
        fs::write(&power_cfg, r#"{}"#).unwrap();
        assert_eq!(
            effective_idle_minutes_with(&table, &lock_cfg, &power_cfg, Some("performance"), false, false),
            0
        );
        assert_eq!(
            effective_idle_minutes_with(&table, &lock_cfg, &power_cfg, Some("performance"), true, false),
            10
        );

        // Battery-specific Never suppresses idle lock on battery
        fs::write(
            &power_cfg,
            r#"{"display_off_battery": 0, "sleep_after_battery": 0}"#,
        )
        .unwrap();
        assert_eq!(
            effective_idle_minutes_with(&table, &lock_cfg, &power_cfg, Some("balanced"), true, false),
            0
        );

        // presentation_mode=true suppresses idle lock
        fs::write(
            &power_cfg,
            r#"{"display_off": 10, "sleep_after": 30, "presentation_mode": true}"#,
        )
        .unwrap();
        assert_eq!(
            effective_idle_minutes_with(&table, &lock_cfg, &power_cfg, Some("balanced"), false, false),
            0
        );

        // 3. No explicit idle_minutes + power/config.json with display=10 / sleep=30 -> default 10
        fs::write(&power_cfg, r#"{"display_off": 10, "sleep_after": 30}"#).unwrap();
        assert_eq!(
            effective_idle_minutes_with(&table, &lock_cfg, &power_cfg, Some("balanced"), false, false),
            10
        );

        // Live session -> 0
        assert_eq!(
            effective_idle_minutes_with(&table, &lock_cfg, &power_cfg, Some("balanced"), false, true),
            0
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_battery_detection_and_xset_idle_parser() {
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-lockd-psu-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        assert!(!is_on_battery_in(&dir));

        fs::create_dir_all(dir.join("AC")).unwrap();
        fs::write(dir.join("AC/type"), "Mains\n").unwrap();
        fs::write(dir.join("AC/online"), "1\n").unwrap();
        fs::create_dir_all(dir.join("BAT0")).unwrap();
        fs::write(dir.join("BAT0/type"), "Battery\n").unwrap();
        fs::write(dir.join("BAT0/status"), "Charging\n").unwrap();
        assert!(!is_on_battery_in(&dir));

        fs::write(dir.join("AC/online"), "0\n").unwrap();
        fs::write(dir.join("BAT0/status"), "Discharging\n").unwrap();
        assert!(is_on_battery_in(&dir));

        let _ = fs::remove_dir_all(&dir);

        let xset_never = "\
Screen Saver:
  timeout:  0    cycle:  600
DPMS (Display Power Management Signaling):
  DPMS is Disabled
";
        assert!(parse_xset_q_suppresses_idle(xset_never));

        let xset_active = "\
Screen Saver:
  timeout:  0    cycle:  600
DPMS (Display Power Management Signaling):
  Standby: 0    Suspend: 0    Off: 600
  DPMS is Enabled
";
        assert!(!parse_xset_q_suppresses_idle(xset_active));
    }

    #[test]
    fn test_idle_poll_timeout_sleeps_until_limit() {
        const MIN: u64 = 60_000;
        // Pinned 10 min, 3 min idle: sleep exactly the remaining 7 min (+ slack), not 15 s
        let t = idle_poll_timeout_ms(10, MIN, Some(3 * MIN), true, false, 15_000);
        assert_eq!(t, (7 * MIN + 50) as libc::c_int);
        // Limit already reached (locked / suppressed): slow fallback, never a busy loop
        assert_eq!(idle_poll_timeout_ms(10, MIN, Some(11 * MIN), true, false, 15_000), 15_000);
        assert_eq!(idle_poll_timeout_ms(10, MIN, Some(10 * MIN), true, false, 0), 1);
        // Not pinned: capped at the 60 s power-plan re-check
        assert_eq!(idle_poll_timeout_ms(10, MIN, Some(0), false, false, 15_000), 60_000);
        assert_eq!(idle_poll_timeout_ms(0, MIN, Some(0), false, false, 15_000), 60_000);
        // Idle lock off and pinned: block forever (0.00 % idle CPU)
        assert_eq!(idle_poll_timeout_ms(0, MIN, Some(0), true, false, 15_000), -1);
        // No X11 idle probe at all: block forever unless the sleep inhibitor needs a retry
        assert_eq!(idle_poll_timeout_ms(10, MIN, None, true, false, 15_000), -1);
        assert_eq!(idle_poll_timeout_ms(10, MIN, None, true, true, 15_000), 15_000);
        assert_eq!(idle_poll_timeout_ms(10, MIN, Some(0), true, true, 15_000), 15_000);
        // Huge / hostile values saturate instead of overflowing
        let big = idle_poll_timeout_ms(i64::MAX, u64::MAX, Some(0), true, false, 15_000);
        assert_eq!(big, libc::c_int::MAX);
        assert_eq!(idle_poll_timeout_ms(-5, MIN, Some(0), true, false, 15_000), -1);
    }

    #[test]
    fn test_idle_poll_timeout_never_sub_second_when_idle() {
        const MIN: u64 = 60_000;
        // Never auto-lock (pinned 0): block forever for every observed idle time.
        for idle_now in [0, 499, 30 * MIN, u64::MAX] {
            assert_eq!(idle_poll_timeout_ms(0, MIN, Some(idle_now), true, false, 15_000), -1);
        }
        // Lock in 10 min, user active a moment ago: one wakeup at the deadline, not every 500 ms.
        let t = idle_poll_timeout_ms(10, MIN, Some(500), true, false, 15_000);
        assert_eq!(t as u64, 10 * MIN - 500 + 50);
        // Every reachable state sleeps at least ~1 s unless the deadline is truly that close.
        for (mins, idle_now, pinned, retry) in [
            (10, 0, true, false),
            (10, 0, false, false),
            (0, 0, false, false),
            (10, 10 * MIN, true, false),
            (10, 0, true, true),
        ] {
            let t = idle_poll_timeout_ms(mins, MIN, Some(idle_now), pinned, retry, 15_000);
            assert!(t == -1 || t >= 1_000, "{mins} {idle_now} {pinned} {retry} -> {t}");
        }
    }

    #[test]
    fn test_power_timeout_parsing_malformed() {
        assert_eq!(parse_power_timeout(&json!(-3)), Some(0));
        assert_eq!(parse_power_timeout(&json!(99_999)), Some(1440));
        assert_eq!(parse_power_timeout(&json!(" Never ")), Some(0));
        assert_eq!(parse_power_timeout(&json!("12")), Some(12));
        assert_eq!(parse_power_timeout(&json!("12.5")), None);
        assert_eq!(parse_power_timeout(&json!(1.5)), None);
        assert_eq!(parse_power_timeout(&json!(null)), None);
        assert_eq!(parse_power_timeout(&json!([1])), None);
        // Wrong-typed power config never suppresses the idle lock by accident
        let mut p = Map::new();
        p.insert("plan_timeouts".into(), json!("garbage"));
        p.insert("display_off".into(), json!({"x": 1}));
        assert!(!power_suppresses_idle_lock(&p, Some("balanced"), false));
        assert!(!parse_xset_q_suppresses_idle(""));
        assert!(!parse_xset_q_suppresses_idle("\u{0}\u{1}garbage\n  timeout:\n"));
    }

    #[test]
    fn test_trusted_logind_signal_and_max_performance_plan_and_screensaver_table() {
        // Fake / missing / mismatched logind sender MUST be rejected (HIGH F1 guard).
        let sp = "/org/freedesktop/login1/session/_1";
        assert!(!is_trusted_logind_signal(None, Some(":1.5"), Some(sp), Some(sp)));
        assert!(!is_trusted_logind_signal(Some(""), Some(":1.5"), Some(sp), Some(sp)));
        assert!(!is_trusted_logind_signal(Some(":1.5"), Some(":1.99"), Some(sp), Some(sp)));
        assert!(!is_trusted_logind_signal(Some(":1.5"), None, Some(sp), Some(sp)));
        assert!(!is_trusted_logind_signal(
            Some(":1.5"),
            Some(":1.5"),
            Some(sp),
            Some("/org/freedesktop/login1/session/_2")
        ));
        assert!(!is_trusted_logind_signal(Some(":1.5"), Some(":1.5"), Some(""), Some(sp)));
        assert!(is_trusted_logind_signal(Some(":1.5"), Some(":1.5"), Some(sp), Some(sp)));
        // Manager.PrepareForSleep has expected_session = None, still requires matching owner
        assert!(!is_trusted_logind_signal(Some(":1.5"), Some(":1.99"), None, None));
        assert!(is_trusted_logind_signal(Some(":1.5"), Some(":1.5"), None, None));

        // max-performance normalizes distinctly and shares AC (0, 0) Never defaults
        assert_eq!(normalize_power_plan("max-performance"), Some("max-performance"));
        assert_eq!(normalize_power_plan("  Max  "), Some("max-performance"));
        assert_eq!(plan_timeout_defaults("max-performance"), (0, 0, 30, 60));
        let p = Map::new();
        assert!(power_suppresses_idle_lock(&p, Some("max-performance"), false));
        assert!(!power_suppresses_idle_lock(&p, Some("max-performance"), true));

        // ScreenSaver inhibit table enforces caller identity when removing cookies
        let mut tbl = ScreenSaverInhibitTable::default();
        let c1 = tbl.add(Some(":1.10".into()), "chromium".into(), "video".into());
        assert_ne!(c1, 0);
        assert!(!tbl.remove(c1, Some(":1.99")), "foreign caller must not clear another app's inhibit");
        assert_eq!(tbl.entries.len(), 1);
        assert!(tbl.remove(c1, Some(":1.10")));
        assert!(tbl.entries.is_empty());
    }
}
