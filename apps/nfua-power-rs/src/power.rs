//! Shared core of `nfua-power-rs`: settings table, per-plan timeouts, logind & UPower
//! D-Bus helpers (`zbus`), `powerprofilesctl` plan management, local overrides, and IPC helpers.

use crate::cooling;
use crate::gpu_tune;
use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::ipc;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedFd as ZOwnedFd, OwnedValue};

pub const APP: &str = "nfua-power";
pub const UI_APP: &str = "nfua-power-ui";
pub const ID: &str = "power";
pub const WHO: &str = APP;
pub const WHY: &str = "Power Options handles the power and sleep buttons";
pub const KEYS_WHAT: &str =
    "handle-power-key:handle-suspend-key:handle-hibernate-key:handle-lid-switch";
pub const KEYS_WHAT_BASE: &str =
    "handle-power-key:handle-suspend-key:handle-hibernate-key";
pub const KEYS_NEEDED: &[&str] = &[
    "handle-power-key",
    "handle-suspend-key",
    "handle-hibernate-key",
    "handle-lid-switch",
];
pub const KEYS_NEEDED_BASE: &[&str] = &[
    "handle-power-key",
    "handle-suspend-key",
    "handle-hibernate-key",
];
pub const IDLE_WHY: &str = "Presentation mode: the PC is set never to sleep";
pub const XFPM: &str = "xfce4-power-manager";
pub const XFPM_COMM: &str = "xfce4-power-man";

pub const UP_DEST: &str = "org.freedesktop.UPower";
pub const UP_PATH: &str = "/org/freedesktop/UPower";
pub const UP_DISPLAY: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
const BATTERY_TYPE: u32 = 2;

pub const ACTIONS: &[&str] = &[
    "nothing",
    "sleep",
    "hibernate",
    "shutdown",
    "display_off",
    "ask",
];
pub const LID_ACTIONS: &[&str] = &["nothing", "sleep", "hibernate", "shutdown", "display_off"];
pub const TIMES: &[i64] = &[1, 2, 3, 5, 10, 15, 20, 25, 30, 45, 60, 120, 180, 240, 300, 0];
pub const PLANS: &[&str] = &["balanced", "power-saver", "performance", "max-performance"];
pub const TIMEOUT_KEYS: &[&str] = &[
    "display_off",
    "sleep_after",
    "display_off_battery",
    "sleep_after_battery",
];
pub const SAVER_LEVELS: &[i64] = &[0, 10, 15, 20, 25, 30, 40, 50, 60, 70, 80, 90, 100];
pub const PER_SOURCE: &[&str] = &[
    "button",
    "sleep_button",
    "lid",
    "display_off",
    "sleep_after",
];

pub fn action_text(action: &str) -> &'static str {
    match action {
        "nothing" => "Do nothing",
        "sleep" => "Sleep",
        "hibernate" => "Hibernate",
        "shutdown" => "Shut down",
        "display_off" => "Turn off the display",
        "ask" => "Ask what to do (Shut Down box)",
        _ => "Do nothing",
    }
}

pub fn plan_text(plan: &str) -> &'static str {
    match plan {
        "balanced" => "Balanced",
        "power-saver" => "Power saver",
        "performance" => "High performance",
        "max-performance" => "Maximum performance",
        _ => "Balanced",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanDefaults {
    pub display_off: i64,
    pub sleep_after: i64,
    pub display_off_battery: i64,
    pub sleep_after_battery: i64,
    pub lock_on_idle: bool,
    pub hdd_spindown: i64,
}

pub fn plan_defaults(plan: &str) -> PlanDefaults {
    match normalize_plan(plan).as_str() {
        "max-performance" => PlanDefaults {
            display_off: 0,
            sleep_after: 0,
            display_off_battery: 0,
            sleep_after_battery: 0,
            lock_on_idle: false,
            hdd_spindown: 0,
        },
        "performance" => PlanDefaults {
            display_off: 0,
            sleep_after: 0,
            display_off_battery: 30,
            sleep_after_battery: 60,
            lock_on_idle: false,
            hdd_spindown: 0,
        },
        "power-saver" => PlanDefaults {
            display_off: 5,
            sleep_after: 15,
            display_off_battery: 3,
            sleep_after_battery: 10,
            lock_on_idle: true,
            hdd_spindown: 10,
        },
        _ => PlanDefaults {
            display_off: 10,
            sleep_after: 30,
            display_off_battery: 5,
            sleep_after_battery: 15,
            lock_on_idle: true,
            hdd_spindown: 20,
        },
    }
}

pub fn plan_timeout_defaults(plan: &str) -> [(&'static str, i64); 4] {
    let d = plan_defaults(plan);
    [
        ("display_off", d.display_off),
        ("sleep_after", d.sleep_after),
        ("display_off_battery", d.display_off_battery),
        ("sleep_after_battery", d.sleep_after_battery),
    ]
}

pub fn power_env(name: &str) -> Option<String> {
    env::var(format!("NFUA_POWER_{name}")).ok().filter(|s| !s.is_empty())
}

pub fn in_test() -> bool {
    env::var("NFUA_COMMON_HIDDEN").ok().as_deref() == Some("1")
}

pub fn is_live_session() -> bool {
    if power_env("TEST_LIVE").as_deref() == Some("1") {
        return true;
    }
    fs::read_to_string("/proc/cmdline")
        .map(|s| s.split_whitespace().any(|t| t == "boot=casper" || t == "boot=live"))
        .unwrap_or(false)
}

pub fn packaged() -> bool {
    if in_test() && power_env("TEST_PACKAGED").as_deref() == Some("1") {
        return true;
    }
    paths::install_kind() == paths::InstallKind::System
}

pub fn config_dir() -> PathBuf {
    paths::app_dir(XdgKind::Config, ID)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join(ID))
}

pub fn cache_dir() -> PathBuf {
    paths::app_dir(XdgKind::Cache, ID)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Cache).join("nfua").join(ID))
}

pub fn config_file() -> PathBuf {
    config_dir().join("config.json")
}

pub fn daemon_socket_path() -> PathBuf {
    if let Some(s) = power_env("SOCKET") {
        return PathBuf::from(s);
    }
    ipc::socket_path(APP, false)
}

pub fn ui_socket_path() -> PathBuf {
    ipc::socket_path(UI_APP, false)
}

pub fn key_for(key: &str, on_battery: bool) -> String {
    if on_battery && PER_SOURCE.contains(&key) {
        format!("{key}_battery")
    } else {
        key.to_string()
    }
}

/// Format minutes identically to `power.py:time_text`:
/// `0 -> "Never"`, `1 -> "1 minute"`, `90 -> "1 hour 30 minutes"`, `120 -> "2 hours"`.
pub fn time_text(minutes: i64) -> String {
    if minutes <= 0 {
        return "Never".to_string();
    }
    let h = minutes / 60;
    let m = minutes % 60;
    let mut parts = Vec::new();
    if h > 0 {
        parts.push(if h == 1 {
            "1 hour".to_string()
        } else {
            format!("{h} hours")
        });
    }
    if m > 0 {
        parts.push(if m == 1 {
            "1 minute".to_string()
        } else {
            format!("{m} minutes")
        });
    }
    parts.join(" ")
}

/// Classic `TIMES` list (`Never` last), with custom positive `current` inserted in numeric order.
pub fn time_items(current: Option<i64>) -> Vec<(i64, String)> {
    let mut vals: Vec<i64> = TIMES.to_vec();
    if let Some(cur) = current {
        if cur > 0 && !vals.contains(&cur) {
            vals.push(cur);
        }
    }
    vals.sort_by_key(|&v| (v == 0, v));
    vals.into_iter().map(|v| (v, time_text(v))).collect()
}

pub fn normalize_plan(name: &str) -> String {
    match name.trim().to_ascii_lowercase().as_str() {
        "max"
        | "max-performance"
        | "max_performance"
        | "maximum"
        | "maximum-performance"
        | "maximum_performance"
        | "ultimate"
        | "ultimate-performance"
        | "ultimate_performance" => "max-performance".into(),
        "high-performance" | "high_performance" | "performance" => "performance".into(),
        "saver" | "powersaver" | "power-saver" | "power_saver" => "power-saver".into(),
        "balanced" => "balanced".into(),
        other => other.into(),
    }
}

pub fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert("button", KeySpec::word("ask", ACTIONS, "When I press the power button (plugged in)"));
    t.insert("button_battery", KeySpec::word("ask", ACTIONS, "When I press the power button (on battery)"));
    t.insert("sleep_button", KeySpec::word("sleep", ACTIONS, "When I press the sleep button (plugged in)"));
    t.insert("sleep_button_battery", KeySpec::word("sleep", ACTIONS, "When I press the sleep button (on battery)"));
    t.insert("lid", KeySpec::word("sleep", LID_ACTIONS, "When I close the lid (plugged in; laptops)"));
    t.insert("lid_battery", KeySpec::word("sleep", LID_ACTIONS, "When I close the lid (on battery; laptops)"));
    t.insert("display_off", KeySpec::int(10, 0, 300, "Turn off the display after N minutes (0 = Never; plugged in)"));
    t.insert("display_off_battery", KeySpec::int(5, 0, 300, "Turn off the display after N minutes on battery (0 = Never)"));
    t.insert(
        "display_method",
        KeySpec::word(
            "dpms",
            &["dpms", "brightness"],
            "dpms = the X server turns the signal off (default); brightness = local screen-off-keyonly program",
        ),
    );
    t.insert("sleep_after", KeySpec::int(30, 0, 300, "Put the computer to sleep after N minutes without input (0 = Never; plugged in)"));
    t.insert("sleep_after_battery", KeySpec::int(15, 0, 300, "Put the computer to sleep after N minutes on battery (0 = Never)"));
    t.insert("hdd_spindown", KeySpec::int(0, 0, 300, "Turn off hard disk after N minutes without I/O (0 = Never)"));
    t.insert(
        "lock_on_idle",
        KeySpec::bool(
            true,
            "Lock the session after idle timeout (false = never return to the login screen automatically)",
        ),
    );
    t.insert("saver_threshold", KeySpec::int(20, 0, 100, "Turn battery saver (plan Power saver) on automatically at N % battery (0 = Never)"));
    t.insert(
        "wakeup_password",
        KeySpec::bool(
            true,
            "Require a password on wakeup: the lock screen locks before the PC sleeps",
        ),
    );
    t.insert(
        "ac_battery_auto_profile",
        KeySpec::bool(
            false,
            "On battery-equipped PCs: drop refresh rate to 60 Hz and switch to Power saver / Balanced on AC unplug",
        ),
    );
    t.insert(
        "fan_boost",
        KeySpec::word(
            "auto",
            &["auto", "on", "off"],
            "Verified hwmon fan boost: auto (fallback on High performance), on, or off",
        ),
    );
    t.insert(
        "vendor_fan_mode",
        KeySpec::word(
            "auto",
            &["auto", "normal", "silent", "performance", "no-noise"],
            "Vendor laptop fan mode (auto follows power plan when lg-laptop fan_mode is exposed)",
        ),
    );
    t.insert(
        "theme",
        KeySpec::word("follow", &["follow", "dark", "light"], "the Power Options window's look"),
    );
    t
}

/// Parse a setting value with the exact extra semantics of `power.py` (`never`/`off` -> `0`,
/// `fan_boost` bool/words, logind `CanSuspend`/`CanHibernate` checks).
pub fn parse_setting_value(key: &str, raw: &Value) -> Result<Value, String> {
    let table = key_table();
    let Some(spec) = table.get(key) else {
        return Err(format!("unknown setting {key:?}"));
    };
    let as_str = match raw {
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Number(n) => n.to_string(),
        _ => return Err(format!("{key}: invalid value {raw}")),
    };
    let low = as_str.trim().to_ascii_lowercase();

    match key {
        "display_off" | "display_off_battery" | "saver_threshold" | "hdd_spindown" => {
            if low == "never" || low == "off" {
                return Ok(json!(0));
            }
            spec.parse_value(raw)
        }
        "sleep_after" | "sleep_after_battery" => {
            let v = if low == "never" || low == "off" {
                json!(0)
            } else {
                spec.parse_value(raw)?
            };
            if v.as_i64().unwrap_or(0) > 0 && !possible("sleep") {
                return Err(format!(
                    "this PC cannot sleep (logind CanSuspend = {})",
                    can("suspend")
                ));
            }
            Ok(v)
        }
        "button" | "button_battery" | "sleep_button" | "sleep_button_battery" | "lid" | "lid_battery" => {
            let v = spec.parse_value(raw)?;
            let act = v.as_str().unwrap_or("nothing");
            if !possible(act) {
                let (cap, meth) = if act == "sleep" {
                    ("suspend", "Suspend")
                } else {
                    ("hibernate", "Hibernate")
                };
                return Err(format!(
                    "{act} is not possible on this PC (logind Can{meth} = {})",
                    can(cap)
                ));
            }
            Ok(v)
        }
        "fan_boost" => {
            if matches!(low.as_str(), "auto") {
                Ok(json!("auto"))
            } else if matches!(low.as_str(), "1" | "true" | "yes" | "on") {
                Ok(json!("on"))
            } else if matches!(low.as_str(), "0" | "false" | "no" | "off") {
                Ok(json!("off"))
            } else {
                Err("fan_boost: must be auto, on, or off".into())
            }
        }
        _ => spec.parse_value(raw),
    }
}

pub fn parse_many_settings(values: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let mut out = Map::new();
    for (k, v) in values {
        out.insert(k.clone(), parse_setting_value(k, v)?);
    }
    Ok(out)
}

// ------------------------------------------------------------------ logind (system bus)

const CAN_CACHE_TTL: Duration = Duration::from_secs(30);
static CAN_CACHE: Mutex<Option<HashMap<String, (String, Instant)>>> = Mutex::new(None);

/// Clear cached `CanSuspend` / `CanHibernate` results (e.g. after logind restarts).
pub fn clear_can_cache() {
    if let Ok(mut guard) = CAN_CACHE.lock() {
        if let Some(m) = guard.as_mut() {
            m.clear();
        }
    }
}

/// Method-call timeout of the resident daemon's own system-bus connection: a hung logind,
/// UPower or broker can never stall the power-button loop for longer than this.
pub const DAEMON_METHOD_TIMEOUT: Duration = Duration::from_secs(8);

/// Decode the `%XX` escapes of one D-Bus address value. `None` on a malformed escape.
fn bus_addr_unescape(v: &str) -> Option<String> {
    let b = v.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Lexical `.` / `..` / `//` normalisation for a path that cannot be canonicalised (yet).
fn lexical_normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::Normal(n) => out.push(n),
            _ => {}
        }
    }
    out
}

/// Resolve a socket path as far as the filesystem allows: the full path when it exists, else
/// the canonical parent directory plus the file name, else a lexical normalisation.
fn resolve_socket_path(p: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(p) {
        return c;
    }
    let lex = lexical_normalize(p);
    match (lex.parent(), lex.file_name()) {
        (Some(dir), Some(name)) => fs::canonicalize(dir)
            .map(|d| d.join(name))
            .unwrap_or(lex.clone()),
        _ => lex,
    }
}

/// True when a socket path is (or resolves into) one of `host_dirs`, or is the very same inode
/// as one of `host_sockets` (hard link, bind mount).
fn is_host_socket_in(p: &Path, host_dirs: &[&Path], host_sockets: &[PathBuf]) -> bool {
    use std::os::unix::fs::MetadataExt;
    let resolved = resolve_socket_path(p);
    for sys in host_dirs {
        let sys_c = fs::canonicalize(sys).unwrap_or_else(|_| sys.to_path_buf());
        if resolved.starts_with(sys) || resolved.starts_with(&sys_c) {
            return true;
        }
    }
    let Ok(a) = fs::metadata(&resolved) else {
        return false;
    };
    host_sockets.iter().any(|h| {
        fs::metadata(h).is_ok_and(|b| a.dev() == b.dev() && a.ino() == b.ino())
    })
}

/// True when a socket path is (or resolves into) the host's system-bus directory, or is the
/// very same inode as the host system-bus socket.
pub fn is_host_bus_socket(p: &Path) -> bool {
    is_host_socket_in(
        p,
        &[Path::new("/run/dbus"), Path::new("/var/run/dbus")],
        &[PathBuf::from("/run/dbus/system_bus_socket")],
    )
}

/// True when a D-Bus address can only reach a private (stand-in) bus. Every `unix:path=` entry
/// must resolve (after `//`, `..`, `%XX` escapes and symlinks) outside `/run/dbus`; abstract
/// sockets, `unixexec:`, `systemd:`, `autolaunch:` and unknown transports are refused.
pub fn is_private_bus_address(addr: &str) -> bool {
    address_avoids(addr, &is_host_bus_socket)
}

/// [`is_private_bus_address`] for a session bus: no entry may reach `/run/user` (the real
/// per-user runtime directories) or the real session-bus socket.
pub fn is_private_session_bus_address(addr: &str) -> bool {
    let real = PathBuf::from(format!("/run/user/{}/bus", paths::real_uid()));
    address_avoids(addr, &|p: &Path| {
        is_host_socket_in(p, &[Path::new("/run/user"), Path::new("/var/run/user")], std::slice::from_ref(&real))
    })
}

fn address_avoids(addr: &str, is_host: &dyn Fn(&Path) -> bool) -> bool {
    let addr = addr.trim();
    if addr.is_empty() {
        return false;
    }
    let mut any = false;
    for entry in addr.split(';').map(str::trim).filter(|e| !e.is_empty()) {
        let Some((transport, params)) = entry.split_once(':') else {
            return false;
        };
        match transport {
            "unix" => {
                let mut path = None;
                for kv in params.split(',').filter(|kv| !kv.is_empty()) {
                    let Some((k, v)) = kv.split_once('=') else {
                        return false;
                    };
                    let Some(v) = bus_addr_unescape(v) else {
                        return false;
                    };
                    match k {
                        "path" => path = Some(v),
                        "guid" => {}
                        _ => return false,
                    }
                }
                let Some(p) = path else {
                    return false;
                };
                let p = Path::new(&p);
                if !p.is_absolute() || is_host(p) {
                    return false;
                }
            }
            "tcp" | "nonce-tcp" => {}
            _ => return false,
        }
        any = true;
    }
    any
}

fn system_bus_with(timeout: Option<Duration>) -> Result<Connection, String> {
    use zbus::blocking::connection::Builder;
    let with_timeout = |b: Builder<'static>| match timeout {
        Some(t) => b.method_timeout(t),
        None => b,
    };
    // Unit tests of this crate always count as a test session, whatever `cargo test` inherited.
    if cfg!(test) || in_test() {
        let addr = env::var("DBUS_SYSTEM_BUS_ADDRESS").unwrap_or_default();
        if !is_private_bus_address(&addr) {
            return Err(
                "nfua-power: a test session without private DBUS_SYSTEM_BUS_ADDRESS (refusing the real logind)"
                    .into(),
            );
        }
        return with_timeout(
            Builder::address(addr.as_str())
                .map_err(|e| format!("invalid DBUS_SYSTEM_BUS_ADDRESS: {e}"))?,
        )
        .build()
        .map_err(|e| format!("failed to connect to test system bus: {e}"));
    }
    if let Ok(addr) = env::var("DBUS_SYSTEM_BUS_ADDRESS") {
        if !addr.is_empty() {
            return with_timeout(
                Builder::address(addr.as_str())
                    .map_err(|e| format!("invalid DBUS_SYSTEM_BUS_ADDRESS: {e}"))?,
            )
            .build()
            .map_err(|e| format!("failed to connect to DBUS_SYSTEM_BUS_ADDRESS: {e}"));
        }
    }
    with_timeout(Builder::system().map_err(|e| format!("system bus unavailable: {e}"))?)
        .build()
        .map_err(|e| format!("system bus unavailable: {e}"))
}

/// Safe system bus connection: refuses real system bus inside hidden test sessions unless
/// `DBUS_SYSTEM_BUS_ADDRESS` points to a private test bus ([`is_private_bus_address`]).
pub fn safe_system_bus() -> Result<Connection, String> {
    system_bus_with(None)
}

/// [`safe_system_bus`] for the resident daemon: every method call is bounded by
/// [`DAEMON_METHOD_TIMEOUT`], so a stuck service can never wedge the power-button loop.
pub fn daemon_system_bus() -> Result<Connection, String> {
    system_bus_with(Some(DAEMON_METHOD_TIMEOUT))
}

#[derive(Debug, Clone)]
pub struct InhibitorRow {
    pub what: String,
    pub who: String,
    pub mode: String,
    pub pid: u32,
}

pub fn logind_inhibit(bus: &Connection, what: &str, why: &str, mode: &str) -> Result<ZOwnedFd, String> {
    let reply = bus
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "Inhibit",
            &(what, WHO, why, mode),
        )
        .map_err(|e| format!("Inhibit({what}) failed: {e}"))?;
    reply
        .body()
        .deserialize::<ZOwnedFd>()
        .map_err(|e| format!("Inhibit fd decode failed: {e}"))
}

pub fn logind_call_bool(bus: &Connection, method: &str, interactive: bool) -> Result<(), String> {
    bus.call_method(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1",
        Some("org.freedesktop.login1.Manager"),
        method,
        &(interactive,),
    )
    .map_err(|e| format!("{method} failed: {e}"))?;
    Ok(())
}

pub fn logind_prop_bool(bus: Option<&Connection>, name: &str) -> Option<bool> {
    let owned;
    let b = match bus {
        Some(c) => c,
        None => {
            owned = safe_system_bus().ok()?;
            &owned
        }
    };
    let reply = b
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.login1.Manager", name),
        )
        .ok()?;
    let val = reply.body().deserialize::<OwnedValue>().ok()?;
    bool::try_from(&val).ok()
}

pub fn logind_prop_string(bus: Option<&Connection>, name: &str) -> Option<String> {
    let owned;
    let b = match bus {
        Some(c) => c,
        None => {
            owned = safe_system_bus().ok()?;
            &owned
        }
    };
    let reply = b
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.login1.Manager", name),
        )
        .ok()?;
    let val = reply.body().deserialize::<OwnedValue>().ok()?;
    String::try_from(val).ok()
}

fn can_with<F>(
    cache: &mut HashMap<String, (String, Instant)>,
    now: Instant,
    what: &str,
    query: F,
) -> String
where
    F: FnOnce(&str) -> Option<String>,
{
    if let Some((v, at)) = cache.get(what) {
        if v != "unknown" && now.duration_since(*at) < CAN_CACHE_TTL {
            return v.clone();
        }
    }
    let val = query(what).unwrap_or_else(|| "unknown".into());
    // Never cache a failed/unknown probe for the process lifetime so a transient D-Bus or logind
    // hiccup cannot permanently break suspend/lid handling.
    if val != "unknown" {
        cache.insert(what.to_string(), (val.clone(), now));
    } else {
        cache.remove(what);
    }
    val
}

pub fn can(what: &str) -> String {
    let method = match what {
        "suspend" => "CanSuspend",
        "hibernate" => "CanHibernate",
        _ => return "unknown".into(),
    };
    let now = Instant::now();
    if let Ok(guard) = CAN_CACHE.lock() {
        if let Some((v, at)) = guard.as_ref().and_then(|m| m.get(what)) {
            if v != "unknown" && now.duration_since(*at) < CAN_CACHE_TTL {
                return v.clone();
            }
        }
    }
    let query = |_: &str| {
        safe_system_bus()
            .ok()
            .and_then(|bus| {
                bus.call_method(
                    Some("org.freedesktop.login1"),
                    "/org/freedesktop/login1",
                    Some("org.freedesktop.login1.Manager"),
                    method,
                    &(),
                )
                .ok()
            })
            .and_then(|r| r.body().deserialize::<String>().ok())
    };
    if let Ok(mut guard) = CAN_CACHE.lock() {
        let map = guard.get_or_insert_with(HashMap::new);
        return can_with(map, now, what, query);
    }
    query(what).unwrap_or_else(|| "unknown".into())
}

pub fn possible(action: &str) -> bool {
    match action {
        "sleep" => can("suspend") == "yes",
        "hibernate" => can("hibernate") == "yes",
        other => ACTIONS.contains(&other),
    }
}

pub fn inhibitors(bus: Option<&Connection>) -> Option<Vec<InhibitorRow>> {
    let owned;
    let b = match bus {
        Some(c) => c,
        None => {
            owned = safe_system_bus().ok()?;
            &owned
        }
    };
    let reply = b
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "ListInhibitors",
            &(),
        )
        .ok()?;
    let rows = reply
        .body()
        .deserialize::<Vec<(String, String, String, String, u32, u32)>>()
        .ok()?;
    Some(
        rows.into_iter()
            .map(|(what, who, _why, mode, _uid, pid)| InhibitorRow {
                what,
                who,
                mode,
                pid,
            })
            .collect(),
    )
}

pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: `kill(pid, 0)` checks existence without delivering a signal.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EPERM) {
        return false;
    }
    if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
        if let Some((_, rest)) = stat.rsplit_once(')') {
            if rest.split_whitespace().next() == Some("Z") {
                return false;
            }
        }
    }
    true
}

/// The logind `what` list of the key lock: the lid switch only on a PC known to have a lid.
/// (The daemon decides "known" stickily, so a failed UPower read never narrows the lock.)
pub fn keys_what(include_lid: bool) -> &'static str {
    if include_lid {
        KEYS_WHAT
    } else {
        KEYS_WHAT_BASE
    }
}

pub fn keys_holder_for(
    rows: Option<&[InhibitorRow]>,
    who_names: &[&str],
    include_lid: bool,
) -> Option<u32> {
    let rows = rows?;
    let needed = if include_lid { KEYS_NEEDED } else { KEYS_NEEDED_BASE };
    for r in rows {
        if r.mode != "block" || !who_names.contains(&r.who.as_str()) || !pid_alive(r.pid) {
            continue;
        }
        let parts: HashSet<&str> = r.what.split(':').collect();
        if needed.iter().all(|k| parts.contains(k)) {
            return Some(r.pid);
        }
    }
    None
}

pub fn keys_holder(rows: Option<&[InhibitorRow]>, who_names: &[&str]) -> Option<u32> {
    keys_holder_for(rows, who_names, false)
}

pub fn keys_holders(rows: Option<&[InhibitorRow]>) -> Vec<&InhibitorRow> {
    let Some(rows) = rows else {
        return Vec::new();
    };
    rows.iter()
        .filter(|r| {
            r.mode == "block"
                && r.what.split(':').any(|w| w == "handle-power-key")
                && pid_alive(r.pid)
        })
        .collect()
}

// ------------------------------------------------------------------ local overrides

pub fn which(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return if is_executable(&p) { Some(p) } else { None };
    }
    if let Ok(path_var) = env::var("PATH") {
        // Empty and relative PATH entries are skipped: the daemon must never run a program
        // from whatever directory it happens to be in.
        for d in path_var.split(':').filter(|d| d.starts_with('/')) {
            let p = Path::new(d).join(name);
            if is_executable(&p) {
                return Some(p);
            }
        }
    }
    if !in_test() {
        let p = paths::home_dir().join(".local/bin").join(name);
        if is_executable(&p) {
            return Some(p);
        }
    }
    None
}

fn is_executable(p: &Path) -> bool {
    if !p.is_file() {
        return false;
    }
    let Ok(cpath) = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: Valid NUL-terminated path passed to POSIX `access`.
    unsafe { libc::access(cpath.as_ptr(), libc::X_OK) == 0 }
}

pub fn override_prog(job: &str) -> Option<PathBuf> {
    if power_env("NO_OVERRIDES").as_deref() == Some("1") {
        return None;
    }
    let name = match job {
        "display_off" => "screen-off-keyonly",
        "shutdown" => "shutdown-countdown",
        _ => return None,
    };
    which(name)
}

// ------------------------------------------------------------------ UPower

#[derive(Debug, Clone, PartialEq)]
pub struct BatteryInfo {
    pub present: bool,
    pub percent: Option<f64>,
    pub state: Option<String>,
    pub time_to_empty: Option<i64>,
    pub warning: String,
}

impl Default for BatteryInfo {
    fn default() -> Self {
        Self {
            present: false,
            percent: None,
            state: None,
            time_to_empty: None,
            warning: "none".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct UpowerState {
    pub reachable: bool,
    pub lid_present: bool,
    pub lid_closed: bool,
    pub on_battery: bool,
    pub battery: BatteryInfo,
}

impl UpowerState {
    pub fn is_laptop(&self) -> bool {
        self.lid_present || self.battery.present
    }

    pub fn effective_on_battery(&self) -> bool {
        self.on_battery && self.is_laptop()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "reachable": self.reachable,
            "lid_present": self.lid_present,
            "lid_closed": self.lid_closed,
            "on_battery": self.on_battery,
            "battery": {
                "present": self.battery.present,
                "percent": self.battery.percent,
                "state": self.battery.state,
                "time_to_empty": self.battery.time_to_empty,
                "warning": self.battery.warning,
            }
        })
    }
}

pub fn upower(bus: Option<&Connection>) -> UpowerState {
    let mut out = UpowerState::default();
    let owned;
    let b = match bus {
        Some(c) => c,
        None => match safe_system_bus() {
            Ok(c) => {
                owned = c;
                &owned
            }
            Err(_) => return out,
        },
    };
    let Ok(reply) = b.call_method(
        Some(UP_DEST),
        UP_PATH,
        Some("org.freedesktop.DBus.Properties"),
        "GetAll",
        &(UP_DEST,),
    ) else {
        return out;
    };
    let Ok(props) = reply.body().deserialize::<HashMap<String, OwnedValue>>() else {
        return out;
    };
    out.reachable = true;
    out.lid_present = props
        .get("LidIsPresent")
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false);
    out.lid_closed = props
        .get("LidIsClosed")
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false);
    out.on_battery = props
        .get("OnBattery")
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false);

    if let Ok(drep) = b.call_method(
        Some(UP_DEST),
        UP_DISPLAY,
        Some("org.freedesktop.DBus.Properties"),
        "GetAll",
        &("org.freedesktop.UPower.Device",),
    ) {
        if let Ok(dprops) = drep.body().deserialize::<HashMap<String, OwnedValue>>() {
            let present = dprops
                .get("IsPresent")
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(false);
            let dev_type = dprops
                .get("Type")
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0);
            if present && dev_type == BATTERY_TYPE {
                let pct = dprops
                    .get("Percentage")
                    .and_then(|v| f64::try_from(v).ok())
                    .map(|p| (p * 10.0).round() / 10.0);
                let state_num = dprops
                    .get("State")
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let state = match state_num {
                    1 => "charging",
                    2 => "discharging",
                    3 => "empty",
                    4 => "fully charged",
                    5 => "pending charge",
                    6 => "pending discharge",
                    _ => "unknown",
                }
                .to_string();
                let tte = dprops
                    .get("TimeToEmpty")
                    .and_then(|v| i64::try_from(v).ok())
                    .filter(|&v| v > 0);
                let warn = dprops
                    .get("WarningLevel")
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let warning = match warn {
                    1 => "none",
                    2 => "discharging",
                    3 => "low",
                    4 => "critical",
                    5 => "action",
                    _ => "none",
                }
                .to_string();
                out.battery = BatteryInfo {
                    present: true,
                    percent: pct,
                    state: Some(state),
                    time_to_empty: tte,
                    warning,
                };
            }
        }
    }
    out
}

// ------------------------------------------------------------------ xfce4-power-manager

pub fn xfpm_pids() -> Vec<u32> {
    let mut out = Vec::new();
    let me = paths::real_uid();
    let disp = env::var("DISPLAY").unwrap_or_default();
    let Ok(rd) = fs::read_dir("/proc") else {
        return out;
    };
    for ent in rd.flatten() {
        let name = ent.file_name();
        let Some(s) = name.to_str() else { continue };
        let Ok(pid) = s.parse::<u32>() else { continue };
        let Ok(comm) = fs::read_to_string(format!("/proc/{pid}/comm")) else {
            continue;
        };
        if comm.trim() != XFPM_COMM {
            continue;
        }
        // Check uid
        use std::os::unix::fs::MetadataExt;
        let Ok(meta) = fs::metadata(format!("/proc/{pid}")) else {
            continue;
        };
        if meta.uid() != me {
            continue;
        }
        let Ok(raw_env) = fs::read(format!("/proc/{pid}/environ")) else {
            continue;
        };
        let proc_disp = raw_env
            .split(|&b| b == 0)
            .find_map(|kv| kv.strip_prefix(b"DISPLAY="))
            .map(|v| String::from_utf8_lossy(v).into_owned())
            .unwrap_or_default();
        if proc_disp == disp {
            out.push(pid);
        }
    }
    out
}

// ------------------------------------------------------------------ power plans

#[derive(Debug, Clone, Default)]
pub struct PlansInfo {
    pub active: Option<String>,
    pub offered: Vec<String>,
    pub ppd_offered: Vec<String>,
    pub drivers: HashMap<String, String>,
    pub error: Option<String>,
}

impl PlansInfo {
    pub fn only_placeholder(&self) -> bool {
        !self.drivers.is_empty()
            && self.drivers.values().all(|v| {
                let first = v.split(',').next().unwrap_or("").trim();
                first == "placeholder" && !v.contains(',')
            })
    }
}

pub fn ppd_tool() -> String {
    power_env("PPCTL").unwrap_or_else(|| "powerprofilesctl".into())
}

pub fn saved_plan(data: Option<&Map<String, Value>>) -> Option<String> {
    let owned;
    let raw = match data {
        Some(d) => d,
        None => {
            owned = config::read(&config_file());
            &owned
        }
    };
    raw.get("plan")
        .and_then(Value::as_str)
        .map(normalize_plan)
        .filter(|p| PLANS.contains(&p.as_str()))
}

pub fn ppd_target_for_plan(plan: &str, ppd_offered: &[String]) -> Option<&'static str> {
    match plan {
        "max-performance" | "performance" => {
            if ppd_offered.iter().any(|p| p == "performance") {
                Some("performance")
            } else if ppd_offered.iter().any(|p| p == "balanced") {
                Some("balanced")
            } else {
                None
            }
        }
        "power-saver" => {
            if ppd_offered.iter().any(|p| p == "power-saver") {
                Some("power-saver")
            } else {
                None
            }
        }
        "balanced" => {
            if ppd_offered.iter().any(|p| p == "balanced") {
                Some("balanced")
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Upper bound for one `powerprofilesctl` call (it talks to a D-Bus service that may hang).
pub const PPD_TIMEOUT: Duration = Duration::from_secs(5);

/// `Command::output` with a hard deadline: on timeout the child is killed and reaped and a
/// `TimedOut` error returned. stdout/stderr are drained on helper threads so a chatty child can
/// never deadlock on a full pipe.
pub fn output_with_timeout(cmd: &mut Command, timeout: Duration) -> std::io::Result<std::process::Output> {
    use std::io::Read;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out_t = drain(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err_t = drain(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("timed out after {} ms", timeout.as_millis()),
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    Ok(std::process::Output {
        status,
        stdout: out_t.join().unwrap_or_default(),
        stderr: err_t.join().unwrap_or_default(),
    })
}

pub fn plans() -> PlansInfo {
    let persisted = saved_plan(None);
    let all_plans: Vec<String> = PLANS.iter().map(|s| (*s).to_string()).collect();
    let tool = ppd_tool();
    let out = match output_with_timeout(Command::new(&tool).arg("list"), PPD_TIMEOUT) {
        Ok(o) => o,
        Err(e) => {
            return PlansInfo {
                active: persisted,
                offered: all_plans,
                ppd_offered: Vec::new(),
                drivers: HashMap::new(),
                error: Some(e.to_string()),
            };
        }
    };
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return PlansInfo {
            active: persisted,
            offered: all_plans,
            ppd_offered: Vec::new(),
            drivers: HashMap::new(),
            error: Some(err.chars().take(200).collect()),
        };
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut ppd_active = None;
    let mut ppd_offered = Vec::new();
    let mut drivers: HashMap<String, Vec<String>> = HashMap::new();
    let mut cur: Option<String> = None;

    for line in stdout.lines() {
        let s = line.trim();
        if s.ends_with(':') && s.matches(':').count() == 1 {
            let is_active = s.starts_with('*');
            let name = s
                .trim_start_matches(['*', ' '])
                .trim_end_matches(':')
                .trim()
                .to_string();
            if is_active {
                ppd_active = Some(name.clone());
            }
            ppd_offered.push(name.clone());
            cur = Some(name);
        } else if let Some(ref c) = cur {
            if let Some((k, v)) = s.split_once(':') {
                let kt = k.trim();
                if matches!(kt, "PlatformDriver" | "CpuDriver" | "Driver") {
                    drivers.entry(c.clone()).or_default().push(v.trim().to_string());
                }
            }
        }
    }
    let driver_map = drivers
        .into_iter()
        .map(|(k, v)| (k, v.join(", ")))
        .collect();
    PlansInfo {
        active: persisted.or(ppd_active),
        offered: all_plans,
        ppd_offered,
        drivers: driver_map,
        error: None,
    }
}

pub fn active_plan() -> String {
    active_plan_from(None)
}

/// [`active_plan`] reusing an already fetched [`PlansInfo`] (no extra `powerprofilesctl list`).
pub fn active_plan_from(info: Option<&PlansInfo>) -> String {
    saved_plan(None)
        .or_else(|| match info {
            Some(i) => i.active.clone(),
            None => plans().active,
        })
        .unwrap_or_else(|| "balanced".into())
}

fn is_writable(p: &Path) -> bool {
    if !p.exists() {
        return false;
    }
    let Ok(cpath) = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: Valid NUL-terminated path passed to POSIX `access`.
    unsafe { libc::access(cpath.as_ptr(), libc::W_OK) == 0 }
}

fn apply_max_performance_xset() {
    if cooling::in_automation() || in_test() {
        return;
    }
    if env::var("DISPLAY").unwrap_or_default().is_empty() {
        return;
    }
    if let Some(exe) = which("xset") {
        let mut cmd = Command::new(exe);
        cmd.args(["s", "off", "-dpms", "s", "noblank"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _ = paths::spawn_reaped(&mut cmd);
    }
}

/// True only for `sd*` block devices that explicitly report `queue/rotational == "1"` (spinning HDDs).
/// SATA SSDs (`rotational == "0"`) and NVMe drives are never touched by `hdparm`.
pub fn is_rotational_sd_device(sys_block_dir: &Path, name: &str) -> bool {
    if !name.starts_with("sd") {
        return false;
    }
    fs::read_to_string(sys_block_dir.join(name).join("queue/rotational"))
        .map(|v| v.trim() == "1")
        .unwrap_or(false)
}

fn apply_hdd_keep_awake() {
    if cooling::in_automation() || in_test() {
        return;
    }
    let Some(hdparm) = which("hdparm") else {
        return;
    };
    let sys_block = Path::new("/sys/block");
    let Ok(entries) = fs::read_dir(sys_block) else {
        return;
    };
    for ent in entries.flatten() {
        let name = ent.file_name();
        let Some(s) = name.to_str() else { continue };
        if !is_rotational_sd_device(sys_block, s) {
            continue;
        }
        let dev = PathBuf::from("/dev").join(s);
        if !is_writable(&dev) {
            continue;
        }
        let mut cmd = Command::new(&hdparm);
        cmd.args(["-S", "0", "-B", "255"])
            .arg(&dev)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _ = paths::spawn_reaped(&mut cmd);
    }
}

/// The real `powerprofilesctl set` changes the host's system-wide profile: automation and hidden
/// test sessions may only drive a stand-in tool (`NFUA_POWER_PPCTL`).
pub fn may_run_ppd_set(automation: bool, test: bool, stand_in: bool) -> bool {
    stand_in || !(automation || test)
}

/// Set by the daemon at start: it applies the GPU side of every plan itself (in `apply_all`,
/// keyed on plan + power source), so `set_plan` calls made inside it do not dispatch again.
pub static GPU_TUNED_BY_DAEMON: AtomicBool = AtomicBool::new(false);

pub fn set_plan(name: &str) -> (bool, String) {
    set_plan_ex(name, None, true)
}

/// [`set_plan`] with optional GPU wait budget and control over whether plan-default
/// `lock_on_idle` / `hdd_spindown` / `max-performance` timeouts are applied.
/// Automatic switches (battery saver, AC/battery auto-profile) pass `apply_plan_defaults = false`
/// so the user's `lock_on_idle` preference is preserved.
pub fn set_plan_ex(
    name: &str,
    gpu_wait: Option<Duration>,
    apply_plan_defaults: bool,
) -> (bool, String) {
    set_plan_inner(name, gpu_wait, apply_plan_defaults, false)
}

/// Automatic plan switch made by the resident daemon itself (battery saver, AC/battery
/// auto-profile). Unlike [`set_plan_ex`] it
/// - keeps the user's `lock_on_idle` / `hdd_spindown` choices (no plan defaults),
/// - never runs the cooling sync that may ask polkit for admin rights: the daemon's own
///   `apply_all` runs the background-safe sync once it sees the new plan,
/// - never asks the daemon's own socket (`PLAN_CHANGED` would stall its loop for 1 s),
/// - bounds `powerprofilesctl set` by [`PPD_TIMEOUT`].
pub fn set_plan_auto(name: &str) -> (bool, String) {
    set_plan_inner(name, None, false, true)
}

fn set_plan_inner(
    name: &str,
    gpu_wait: Option<Duration>,
    apply_plan_defaults: bool,
    from_daemon: bool,
) -> (bool, String) {
    let norm = normalize_plan(name);
    if !PLANS.contains(&norm.as_str()) {
        return (
            false,
            format!("unknown plan {norm:?} (balanced, power-saver, performance, max-performance)"),
        );
    }
    // Migrate legacy Beta 4 top-level timeouts into the previous active plan BEFORE changing `plan`.
    let _ = migrate_legacy_timeouts();
    let info = plans();
    let ppd_target = if may_run_ppd_set(cooling::in_automation(), in_test(), power_env("PPCTL").is_some()) {
        ppd_target_for_plan(&norm, &info.ppd_offered)
    } else {
        None
    };
    if let Some(ppd_target) = ppd_target {
        let _ = output_with_timeout(Command::new(ppd_tool()).args(["set", ppd_target]), PPD_TIMEOUT);
    }

    let cfg = config_file();
    let raw = config::read(&cfg);
    let pdef = plan_defaults(&norm);
    let is_max = norm == "max-performance";
    let mut delta = Map::new();
    delta.insert("plan".into(), json!(norm));
    delta.insert("presentation_mode".into(), json!(is_max));
    if apply_plan_defaults {
        delta.insert("lock_on_idle".into(), json!(pdef.lock_on_idle));
        delta.insert("hdd_spindown".into(), json!(pdef.hdd_spindown));
        if is_max {
            let mut per_plan = raw
                .get("plan_timeouts")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut pmap = per_plan
                .get("max-performance")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for (k, v) in plan_timeout_defaults("max-performance") {
                pmap.insert(k.to_string(), json!(v));
            }
            per_plan.insert("max-performance".into(), Value::Object(pmap));
            delta.insert("plan_timeouts".into(), Value::Object(per_plan));
        }
    }
    if let Err(e) = config::merge_write(&cfg, &delta, &[], true) {
        return (false, format!("failed to save plan: {e}"));
    }

    if !cooling::in_automation() && !in_test() {
        let st = settings(Some(&norm), None);
        let fb = st
            .get("fan_boost")
            .and_then(Value::as_str)
            .unwrap_or("auto");
        let vf = st
            .get("vendor_fan_mode")
            .and_then(Value::as_str)
            .unwrap_or("auto");
        let cooling_plan = if is_max { "performance" } else { norm.as_str() };
        let fb_eff = if is_max && fb == "auto" { "on" } else { fb };
        if !from_daemon {
            cooling::sync_for_plan(cooling_plan, None, true, fb_eff, vf);
        }
        if is_max {
            apply_max_performance_xset();
            apply_hdd_keep_awake();
        }
    }
    if from_daemon {
        return (true, norm);
    }
    let s = daemon_socket_path();
    let daemon_took_it = s.exists()
        && matches!(
            ipc::ask(&s, "PLAN_CHANGED", Duration::from_secs(1)),
            ipc::AskResult::Reply(ref r) if r.trim() == "OK"
        );
    if !daemon_took_it && !GPU_TUNED_BY_DAEMON.load(Ordering::Relaxed) {
        let _ = gpu_tune::dispatch(&norm, gpu_wait);
    }
    (true, norm)
}

// ------------------------------------------------------------------ per-plan timeouts & settings

pub fn timeouts_for_plan(plan: Option<&str>, data: Option<&Map<String, Value>>) -> Map<String, Value> {
    let owned;
    let raw = match data {
        Some(d) => d,
        None => {
            owned = config::read(&config_file());
            &owned
        }
    };
    let mut p = match plan {
        Some(name) => normalize_plan(name),
        None => normalize_plan(&active_plan()),
    };
    if !PLANS.contains(&p.as_str()) {
        p = "balanced".into();
    }
    let table = key_table();
    let defaults = plan_timeout_defaults(&p);
    let plan_map = raw
        .get("plan_timeouts")
        .and_then(Value::as_object)
        .and_then(|pp| pp.get(&p))
        .and_then(Value::as_object);

    let mut out = Map::new();
    let legacy_owner = saved_plan(Some(raw)).unwrap_or_else(|| "balanced".into());
    for (k, def_v) in defaults {
        let spec = table.get(k);
        let val = if let Some(v) = plan_map.and_then(|pm| pm.get(k)) {
            spec.map(|s| s.effective(Some(v))).unwrap_or_else(|| json!(def_v))
        } else if p != "max-performance" && p == legacy_owner {
            if let Some(v) = raw.get(k) {
                spec.map(|s| s.effective(Some(v))).unwrap_or_else(|| json!(def_v))
            } else {
                json!(def_v)
            }
        } else {
            json!(def_v)
        };
        out.insert(k.to_string(), val);
    }
    out
}

/// Migrate legacy Beta 4 top-level `display_off` / `sleep_after` (`TIMEOUT_KEYS`) into
/// `plan_timeouts[active]` so switching plans after upgrading does not zero Balanced or
/// Power Saver.
pub fn migrate_legacy_timeouts_in_map(
    raw: &Map<String, Value>,
    fallback_plan: &str,
) -> Option<Map<String, Value>> {
    if !TIMEOUT_KEYS.iter().any(|&k| raw.contains_key(k)) {
        return None;
    }
    let active = saved_plan(Some(raw)).unwrap_or_else(|| {
        let n = normalize_plan(fallback_plan);
        if PLANS.contains(&n.as_str()) {
            n
        } else {
            "balanced".into()
        }
    });
    let table = key_table();
    let mut per_plan = raw
        .get("plan_timeouts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut pmap = per_plan
        .get(&active)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for &k in TIMEOUT_KEYS {
        if let Some(v) = raw.get(k) {
            if !pmap.contains_key(k) {
                let effective = table
                    .get(k)
                    .map(|s| s.effective(Some(v)))
                    .unwrap_or_else(|| v.clone());
                pmap.insert(k.to_string(), effective);
            }
        }
    }
    per_plan.insert(active, Value::Object(pmap));
    let mut delta = Map::new();
    delta.insert("plan_timeouts".into(), Value::Object(per_plan));
    Some(delta)
}

pub fn migrate_legacy_timeouts() -> Result<(), String> {
    let cfg = config_file();
    let raw = config::read(&cfg);
    if !TIMEOUT_KEYS.iter().any(|&k| raw.contains_key(k)) {
        return Ok(());
    }
    let fallback = saved_plan(Some(&raw)).unwrap_or_else(active_plan);
    if let Some(delta) = migrate_legacy_timeouts_in_map(&raw, &fallback) {
        config::merge_write(&cfg, &delta, TIMEOUT_KEYS, true)?;
    }
    Ok(())
}

pub fn all_plan_timeouts(data: Option<&Map<String, Value>>) -> Map<String, Value> {
    let owned;
    let raw = match data {
        Some(d) => d,
        None => {
            owned = config::read(&config_file());
            &owned
        }
    };
    let mut out = Map::new();
    for &p in PLANS {
        out.insert(p.to_string(), Value::Object(timeouts_for_plan(Some(p), Some(raw))));
    }
    out
}

pub fn settings(plan: Option<&str>, data: Option<&Map<String, Value>>) -> Map<String, Value> {
    let owned;
    let raw = match data {
        Some(d) => d,
        None => {
            owned = config::read(&config_file());
            &owned
        }
    };
    let table = key_table();
    let mut eff = table.effective(raw);
    let resolved_plan = match plan {
        Some(p) => {
            let n = normalize_plan(p);
            if PLANS.contains(&n.as_str()) {
                n
            } else {
                "balanced".into()
            }
        }
        None => saved_plan(Some(raw)).unwrap_or_else(active_plan),
    };
    let pdef = plan_defaults(&resolved_plan);
    for (k, v) in timeouts_for_plan(Some(&resolved_plan), Some(raw)) {
        eff.insert(k, v);
    }
    if !raw.contains_key("hdd_spindown") {
        eff.insert("hdd_spindown".into(), json!(pdef.hdd_spindown));
    }
    if !raw.contains_key("lock_on_idle") {
        eff.insert("lock_on_idle".into(), json!(pdef.lock_on_idle));
    }
    eff
}

#[allow(dead_code)]
pub fn clear_active_plan_overrides(
    raw: &Map<String, Value>,
    values: &Map<String, Value>,
    active: &str,
) -> Option<Value> {
    let per_plan = raw.get("plan_timeouts")?.as_object()?;
    if !per_plan.get(active).and_then(Value::as_object).is_some() {
        return None;
    }
    let mut new_per = per_plan.clone();
    let mut changed = false;
    if let Some(pmap) = new_per.get_mut(active).and_then(Value::as_object_mut) {
        for &k in TIMEOUT_KEYS {
            if values.contains_key(k) && pmap.remove(k).is_some() {
                changed = true;
            }
        }
    }
    if changed {
        Some(Value::Object(new_per))
    } else {
        None
    }
}

pub fn write_offline(values: &Map<String, Value>) -> Result<(), String> {
    let _ = migrate_legacy_timeouts();
    let cfg = config_file();
    let raw = config::read(&cfg);
    let mut merge = Map::new();
    let active = active_plan();
    let mut per_plan = raw
        .get("plan_timeouts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut pmap = per_plan
        .get(&active)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut touched_timeouts = false;
    for (k, v) in values {
        if TIMEOUT_KEYS.contains(&k.as_str()) {
            pmap.insert(k.clone(), v.clone());
            touched_timeouts = true;
        } else {
            merge.insert(k.clone(), v.clone());
        }
    }
    if touched_timeouts {
        per_plan.insert(active, Value::Object(pmap));
        merge.insert("plan_timeouts".into(), Value::Object(per_plan));
    }
    let remove = if touched_timeouts { TIMEOUT_KEYS } else { &[] };
    config::merge_write(&cfg, &merge, remove, true).map(|_| ())
}

pub fn send_settings(values: &Map<String, Value>) -> (bool, String) {
    let parsed = match parse_many_settings(values) {
        Ok(p) => p,
        Err(e) => return (false, e),
    };
    let s = daemon_socket_path();
    let _ = migrate_legacy_timeouts();
    let reply = if s.exists() {
        let payload = serde_json::to_string(&parsed).unwrap_or_else(|_| "{}".into());
        ipc::ask(&s, &format!("SETMANY {payload}"), Duration::from_secs(3))
    } else {
        ipc::AskResult::NoServer
    };
    match reply {
        ipc::AskResult::NoServer | ipc::AskResult::NoReply => match write_offline(&parsed) {
            Ok(()) => (true, "saved (handler not running)".into()),
            Err(e) => (false, e),
        },
        ipc::AskResult::Reply(r) if r.starts_with("OK") => (true, "applied".into()),
        ipc::AskResult::Reply(r) => (
            false,
            r.strip_prefix("ERR ")
                .unwrap_or(&r)
                .trim()
                .to_string(),
        ),
    }
}

pub fn send_plan_timeouts(plan: &str, values: &Map<String, Value>) -> (bool, String) {
    let norm = normalize_plan(plan);
    if !PLANS.contains(&norm.as_str()) {
        return (false, format!("unknown plan {norm:?}"));
    }
    let bad: Vec<&String> = values
        .keys()
        .filter(|k| !TIMEOUT_KEYS.contains(&k.as_str()))
        .collect();
    if !bad.is_empty() {
        return (
            false,
            format!(
                "invalid timeout key(s): {}",
                bad.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
            ),
        );
    }
    let parsed = match parse_many_settings(values) {
        Ok(p) => p,
        Err(e) => return (false, e),
    };
    let s = daemon_socket_path();
    let _ = migrate_legacy_timeouts();
    let reply = if s.exists() {
        let payload = json!({"plan": norm, "values": parsed});
        ipc::ask(
            &s,
            &format!("SET_PLAN_TIMEOUTS {}", payload),
            Duration::from_secs(3),
        )
    } else {
        ipc::AskResult::NoServer
    };
    match reply {
        ipc::AskResult::NoServer | ipc::AskResult::NoReply => {
            let cfg = config_file();
            let raw = config::read(&cfg);
            let mut per_plan = raw
                .get("plan_timeouts")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut pmap = per_plan
                .get(&norm)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for (k, v) in parsed {
                pmap.insert(k, v);
            }
            per_plan.insert(norm, Value::Object(pmap));
            let mut delta = Map::new();
            delta.insert("plan_timeouts".into(), Value::Object(per_plan));
            match config::merge_write(&cfg, &delta, &[], true) {
                Ok(_) => (true, "saved (handler not running)".into()),
                Err(e) => (false, e),
            }
        }
        ipc::AskResult::Reply(r) if r.starts_with("OK") => (true, "applied".into()),
        ipc::AskResult::Reply(r) => (
            false,
            r.strip_prefix("ERR ")
                .unwrap_or(&r)
                .trim()
                .to_string(),
        ),
    }
}

pub fn cooling_state(probe: Option<bool>) -> cooling::CoolingState {
    let do_probe = probe.unwrap_or_else(|| {
        env::var_os(cooling::SYSROOT_ENV).is_some() && !cooling::in_automation()
    });
    cooling::inspect(None, do_probe)
}

pub fn minute_seconds() -> f64 {
    power_env("MINUTE")
        .and_then(|s| s.parse::<f64>().ok())
        .map(|v| v.max(0.05))
        .unwrap_or(60.0)
}

// ------------------------------------------------------------------ state for --status

pub fn daemon_status(timeout: Duration) -> Option<Map<String, Value>> {
    let s = daemon_socket_path();
    if !s.exists() {
        return None;
    }
    let ipc::AskResult::Reply(reply) = ipc::ask(&s, "STATUS", timeout) else {
        return None;
    };
    serde_json::from_str::<Map<String, Value>>(&reply).ok()
}

pub fn outside_state() -> Map<String, Value> {
    outside_state_with(&plans())
}

/// [`outside_state`] for a caller that already ran `powerprofilesctl list` (one spawn, not two).
pub fn outside_state_with(info: &PlansInfo) -> Map<String, Value> {
    let rows = inhibitors(None);
    let ours = keys_holder(rows.as_deref(), &[WHO]);
    let xf = xfpm_pids();
    let xf_holds = keys_holder(rows.as_deref(), &[XFPM]).is_some();
    let holders = keys_holders(rows.as_deref());

    let handled: Option<String> = if ours.is_some() {
        Some(APP.into())
    } else if !xf.is_empty() || xf_holds {
        Some(XFPM.into())
    } else {
        holders.first().map(|r| r.who.clone())
    };

    let mut m = Map::new();
    m.insert("plan".into(), json!(info.active));
    m.insert("plans_offered".into(), json!(info.offered));
    m.insert("ppd_plans_offered".into(), json!(info.ppd_offered));
    m.insert("plan_drivers".into(), json!(info.drivers));
    m.insert("inhibitor_held".into(), json!(ours.is_some()));
    m.insert("inhibitor_pid".into(), json!(ours));
    m.insert("power_key_handled_by".into(), json!(handled));
    m.insert(
        "power_key_unhandled_means".into(),
        if handled.is_some() {
            Value::Null
        } else {
            json!("logind HandlePowerKey (default: poweroff at once)")
        },
    );
    m.insert(
        "xfce4_power_manager".into(),
        json!({"pids": xf, "holds_keys": xf_holds}),
    );
    m.insert("can_suspend".into(), json!(can("suspend")));
    m.insert("can_hibernate".into(), json!(can("hibernate")));
    m.insert("upower".into(), upower(None).to_json());
    m.insert("logind_reachable".into(), json!(rows.is_some()));
    m
}

pub fn full_status() -> Map<String, Value> {
    let mut st = if let Some(d) = daemon_status(Duration::from_secs(1)) {
        d
    } else {
        let c = cooling_state(None);
        let mut m = Map::new();
        m.insert("running".into(), json!(false));
        m.insert("pid".into(), Value::Null);
        m.insert("settings".into(), Value::Object(settings(None, None)));
        m.insert("cooling".into(), c.to_json());
        m.insert("cooling_profile".into(), json!(c.profile));
        m.insert("plan_timeouts".into(), Value::Object(all_plan_timeouts(None)));
        m
    };
    for (k, v) in outside_state() {
        st.insert(k, v);
    }
    let running = st.get("running").and_then(Value::as_bool).unwrap_or(false);
    let hpid = if running {
        st.get("pid").cloned().unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    st.insert("handler_pid".into(), hpid);
    st
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_private_bus_address_passes_the_test_bus_check() {
        let base = env::temp_dir().join(format!("nfua-power-busaddr-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let private = base.join("system_bus_socket");
        fs::write(&private, b"").unwrap();
        let ok = format!("unix:path={}", private.display());
        assert!(is_private_bus_address(&ok));
        assert!(is_private_bus_address(&format!("{ok},guid=0123456789abcdef")));

        for bad in [
            "",
            "unix:path=/run/dbus/system_bus_socket",
            "unix:path=/run//dbus/system_bus_socket",
            "unix:path=/run/./dbus/system_bus_socket",
            "unix:path=/tmp/../run/dbus/system_bus_socket",
            "unix:path=/var/run/dbus/system_bus_socket",
            "unix:path=%2frun%2fdbus%2fsystem_bus_socket",
            "unix:path=/run/dbus/../dbus/system_bus_socket",
            "unix:abstract=/tmp/dbus-test",
            "unix:runtime=yes",
            "unix:path=relative/socket",
            "unixexec:path=/usr/bin/dbus-daemon",
            "systemd:",
            "autolaunch:",
            "unix:path=%zz",
        ] {
            assert!(!is_private_bus_address(bad), "{bad:?} must be refused");
        }
        // A multi-address list is refused if any entry reaches the real bus.
        assert!(!is_private_bus_address(&format!(
            "{ok};unix:path=/run/dbus/system_bus_socket"
        )));
        // A symlink into the real bus directory is refused too.
        let link = base.join("link");
        std::os::unix::fs::symlink("/run/dbus/system_bus_socket", &link).unwrap();
        assert!(!is_private_bus_address(&format!("unix:path={}", link.display())));
        let dirlink = base.join("dirlink");
        std::os::unix::fs::symlink("/run/dbus", &dirlink).unwrap();
        assert!(!is_private_bus_address(&format!(
            "unix:path={}/system_bus_socket",
            dirlink.display()
        )));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn session_bus_check_refuses_the_real_runtime_dir() {
        let uid = paths::real_uid();
        assert!(!is_private_session_bus_address(&format!("unix:path=/run/user/{uid}/bus")));
        assert!(!is_private_session_bus_address(&format!("unix:path=/run//user/{uid}/bus")));
        assert!(!is_private_session_bus_address("unix:path=/run/user/12345/bus"));
        assert!(is_private_session_bus_address("unix:path=/tmp/nfua-test-private/bus"));
    }

    #[test]
    fn bounded_command_is_killed_at_its_deadline() {
        let t0 = Instant::now();
        let err = output_with_timeout(
            Command::new("/bin/sleep").arg("5"),
            Duration::from_millis(150),
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(t0.elapsed() < Duration::from_secs(2));
        let out = output_with_timeout(
            Command::new("/bin/echo").arg("hi"),
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hi");
    }

    #[test]
    fn sleep_button_defaults_to_sleep() {
        let eff = key_table().effective(&Map::new());
        assert_eq!(eff.get("sleep_button").and_then(Value::as_str), Some("sleep"));
        assert_eq!(eff.get("sleep_button_battery").and_then(Value::as_str), Some("sleep"));
    }

    #[test]
    fn can_cache_never_caches_unknown_and_respects_ttl() {
        let mut cache = HashMap::new();
        let t0 = Instant::now();
        let mut calls = 0;

        // First call fails -> "unknown", must NOT be cached.
        let r1 = can_with(&mut cache, t0, "suspend", |_| {
            calls += 1;
            None
        });
        assert_eq!(r1, "unknown");
        assert_eq!(calls, 1);
        assert!(cache.is_empty());

        // Next call immediately retries and succeeds -> cached.
        let r2 = can_with(&mut cache, t0, "suspend", |_| {
            calls += 1;
            Some("yes".into())
        });
        assert_eq!(r2, "yes");
        assert_eq!(calls, 2);

        // Within TTL: served from cache without calling query again.
        let r3 = can_with(&mut cache, t0 + Duration::from_secs(5), "suspend", |_| {
            calls += 1;
            Some("no".into())
        });
        assert_eq!(r3, "yes");
        assert_eq!(calls, 2);

        // After TTL expires: re-queried.
        let r4 = can_with(&mut cache, t0 + CAN_CACHE_TTL + Duration::from_secs(1), "suspend", |_| {
            calls += 1;
            Some("no".into())
        });
        assert_eq!(r4, "no");
        assert_eq!(calls, 3);
    }

    #[test]
    fn hdd_keep_awake_skips_sata_ssds_and_nvme() {
        let root = env::temp_dir().join(format!("nfua-power-rot-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("sda/queue")).unwrap();
        fs::create_dir_all(root.join("sdb/queue")).unwrap();
        fs::create_dir_all(root.join("sdc/queue")).unwrap();
        fs::create_dir_all(root.join("nvme0n1/queue")).unwrap();
        fs::write(root.join("sda/queue/rotational"), "0\n").unwrap(); // SATA SSD
        fs::write(root.join("sdb/queue/rotational"), "1\n").unwrap(); // Spinning HDD
        // sdc has no rotational file
        fs::write(root.join("nvme0n1/queue/rotational"), "1\n").unwrap(); // Non-sd device

        assert!(!is_rotational_sd_device(&root, "sda"), "SATA SSD must be skipped");
        assert!(is_rotational_sd_device(&root, "sdb"), "spinning HDD allowed");
        assert!(!is_rotational_sd_device(&root, "sdc"), "unknown rotational skipped");
        assert!(!is_rotational_sd_device(&root, "nvme0n1"), "non-sd skipped");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn explicit_plan_timeouts_never_spawn_powerprofilesctl() {
        use std::os::unix::fs::PermissionsExt;

        let dir = env::temp_dir().join(format!(
            "nfua-power-no-ppctl-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let hit = dir.join("ppctl-called");
        let fake_ppctl = dir.join("fake-ppctl.sh");
        fs::write(
            &fake_ppctl,
            format!("#!/bin/sh\necho called >> '{}'\nexit 1\n", hit.display()),
        )
        .unwrap();
        let mut perms = fs::metadata(&fake_ppctl).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_ppctl, perms).unwrap();

        let _env = crate::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_ppctl = env::var_os("NFUA_POWER_PPCTL");
        let prev_cfg = env::var_os("XDG_CONFIG_HOME");
        // SAFETY: Test-only env setup; restored before return.
        unsafe {
            env::set_var("NFUA_POWER_PPCTL", &fake_ppctl);
            env::set_var("XDG_CONFIG_HOME", &dir);
        }

        let empty = Map::new();
        let bal = timeouts_for_plan(Some("balanced"), Some(&empty));
        assert!(bal.contains_key("display_off"));
        let all = all_plan_timeouts(Some(&empty));
        assert_eq!(all.len(), PLANS.len());
        let eff = settings(Some("balanced"), Some(&empty));
        assert!(eff.contains_key("display_off"));

        // Restore env before asserting so cleanup always runs cleanly.
        unsafe {
            match prev_ppctl {
                Some(v) => env::set_var("NFUA_POWER_PPCTL", v),
                None => env::remove_var("NFUA_POWER_PPCTL"),
            }
            match prev_cfg {
                Some(v) => env::set_var("XDG_CONFIG_HOME", v),
                None => env::remove_var("XDG_CONFIG_HOME"),
            }
        }

        let spawned = hit.exists();
        let _ = fs::remove_dir_all(&dir);
        assert!(
            !spawned,
            "timeouts_for_plan / all_plan_timeouts / settings with explicit plan must NEVER spawn powerprofilesctl"
        );
    }
}
