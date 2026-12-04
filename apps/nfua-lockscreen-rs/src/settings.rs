//! Settings, paths, XKB layout catalog, and persistent state helpers for `nfua-lockscreen-rs`.
//!
//! 1:1 contract parity with `nfua-lockscreen/lockscreen/settings.py`
//! and `locker.py` state/marker persistence.

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const APP: &str = "nfua-lockscreen";
pub const FILES: &str = "lockscreen";
pub const VERSION: &str = "1.0";
pub const POWER_FILES: &str = "power";
pub const WAKEUP_KEY: &str = "wakeup_password";
pub const DISTRO_PICTURE: &str = "/usr/share/backgrounds/nfua/nfua-crimson-chevron-4k.jpg";
#[allow(dead_code)]
pub const INSTALLED_ROOT: &str = "/usr/lib/nfua/";
pub const EVDEV_XML: &str = "/usr/share/X11/xkb/rules/evdev.xml";

/// Effective lock-screen configuration matching the exact 14 keys of `settings.py`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockConfig {
    pub background: String,
    pub picture: String,
    pub slideshow_folder: String,
    pub slideshow_minutes: i64,
    pub signin_picture: bool,
    pub clock_24h: bool,
    pub show_date: bool,
    pub user_picture: String,
    pub smooth_text: bool,
    pub show_network: bool,
    pub show_power: bool,
    pub show_switch_user: bool,
    pub idle_minutes: i64,
    pub signin_idle_seconds: i64,
}

impl Default for LockConfig {
    fn default() -> Self {
        Self {
            background: "blue".to_string(),
            picture: String::new(),
            slideshow_folder: String::new(),
            slideshow_minutes: 30,
            signin_picture: true,
            clock_24h: true,
            show_date: true,
            user_picture: "~/.face".to_string(),
            smooth_text: true,
            show_network: true,
            show_power: true,
            show_switch_user: true,
            idle_minutes: 10,
            signin_idle_seconds: 60,
        }
    }
}

/// Canonical 14-key CLI specification table matching `lockscreen/settings.py:KEYS`.
pub fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "background",
        KeySpec::word(
            "blue",
            &["blue", "wallpaper", "picture", "slideshow"],
            "lock picture: built-in blue, the desktop wallpaper, one picture file, a slideshow folder",
        ),
    );
    t.insert(
        "picture",
        KeySpec::text("", 1000, true, "picture file for background=picture"),
    );
    t.insert(
        "slideshow_folder",
        KeySpec::text("", 1000, true, "folder of pictures for background=slideshow"),
    );
    t.insert(
        "slideshow_minutes",
        KeySpec::int(30, 1, 1440, "minutes between slideshow pictures"),
    );
    t.insert(
        "signin_picture",
        KeySpec::bool(
            true,
            "show the lock screen background picture (blurred) on the sign-in screen",
        ),
    );
    t.insert(
        "clock_24h",
        KeySpec::bool(true, "24-hour clock (off = 12-hour with AM/PM)"),
    );
    t.insert(
        "show_date",
        KeySpec::bool(true, "show the date under the clock"),
    );
    t.insert(
        "user_picture",
        KeySpec::text(
            "~/.face",
            1000,
            true,
            "round user picture on the sign-in screen",
        ),
    );
    t.insert(
        "smooth_text",
        KeySpec::bool(true, "smooth text on the lock screen (off = hard pixels)"),
    );
    t.insert(
        "show_network",
        KeySpec::bool(true, "network icon at the bottom right"),
    );
    t.insert(
        "show_power",
        KeySpec::bool(
            true,
            "power button (Shut down, Restart, Sleep when the PC can sleep)",
        ),
    );
    t.insert(
        "show_switch_user",
        KeySpec::bool(
            true,
            "Other user at the bottom left (switches to the login screen)",
        ),
    );
    t.insert(
        "idle_minutes",
        KeySpec::int(
            10,
            0,
            720,
            "lock after this many minutes without input; 0 = never",
        ),
    );
    t.insert(
        "signin_idle_seconds",
        KeySpec::int(
            60,
            10,
            600,
            "back to the lock view after this long without a key",
        ),
    );
    t
}

/// Read `NFUA_LOCKSCREEN_<name>` environment variable.
pub fn lock_env_var(name: &str) -> Option<String> {
    env::var(format!("NFUA_LOCKSCREEN_{name}"))
        .ok()
        .filter(|v| !v.is_empty())
}

/// True when running on a live USB session (`boot=casper` in `/proc/cmdline`).
pub fn is_live_session() -> bool {
    if let Ok(v) = env::var("NFUA_TEST_LIVE_SESSION") {
        let low = v.trim().to_ascii_lowercase();
        return matches!(low.as_str(), "1" | "true" | "yes" | "on");
    }
    fs::read_to_string("/proc/cmdline")
        .map(|raw| raw.split_whitespace().any(|tok| tok == "boot=casper"))
        .unwrap_or(false)
}

/// True when running inside a hidden test display / harness.
pub fn in_hidden_test() -> bool {
    paths::in_test() || lock_env_var("TEST_LOCK").as_deref() == Some("1")
}

/// Expand leading `~/` against `$HOME`.
pub fn expand_user(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return paths::home_dir();
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return paths::home_dir().join(rest);
    }
    PathBuf::from(trimmed)
}

pub fn config_dir() -> PathBuf {
    paths::app_dir(XdgKind::Config, FILES)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join(FILES))
}

pub fn config_path() -> PathBuf {
    if let Some(p) = lock_env_var("CONFIG") {
        return PathBuf::from(p);
    }
    config_dir().join("config.json")
}

pub fn install_state_file() -> PathBuf {
    config_dir().join("install-state.json")
}

pub fn power_config_path() -> PathBuf {
    paths::app_dir(XdgKind::Config, POWER_FILES)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join(POWER_FILES))
        .join("config.json")
}

pub fn desktop_config_path() -> PathBuf {
    paths::app_dir(XdgKind::Config, "desktop")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join("desktop"))
        .join("config.json")
}

pub fn state_dir(create: bool) -> PathBuf {
    let d = paths::app_dir(XdgKind::State, FILES)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::State).join("nfua").join(FILES));
    if create {
        let _ = paths::create_dir_0700(&d);
    }
    d
}

pub fn state_path() -> PathBuf {
    state_dir(true).join("state.json")
}

pub fn runtime_dir() -> PathBuf {
    if let Some(over) = lock_env_var("RUNTIME_DIR") {
        let d = PathBuf::from(over);
        let _ = fs::create_dir_all(&d);
        let _ = fs::set_permissions(&d, fs::Permissions::from_mode(0o700));
        return d;
    }
    let uid = paths::effective_uid();
    if env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .is_some()
    {
        let d = paths::runtime_dir().join("nfua").join(FILES);
        let _ = paths::create_dir_0700(&d);
        if paths::verify_private_dir(&d, uid) {
            return d;
        }
    }
    paths::safe_tmp_dir(FILES)
}

/// UI socket path matching `settings.py:ui_socket(display)`.
pub fn ui_socket_path(display: Option<&str>) -> PathBuf {
    if let Ok(over) = env::var("NFUA_LOCK_UI_SOCK") {
        if !over.is_empty() {
            return PathBuf::from(over);
        }
    }
    let raw = display
        .map(str::to_string)
        .or_else(|| env::var("DISPLAY").ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ":0".to_string());
    let disp = raw.split('.').next().unwrap_or(":0").replace('/', "_");
    runtime_dir().join(format!("ui{disp}.sock"))
}

pub fn ui_state_path() -> PathBuf {
    runtime_dir().join("ui-state.json")
}

pub fn daemon_socket_path() -> PathBuf {
    if let Some(p) = lock_env_var("SOCKET") {
        return PathBuf::from(p);
    }
    nfua_common_rs::ipc::socket_path(APP, false)
}

/// True when the current binary is a system-packaged install (`/usr/lib/nfua-os/`, `/usr/lib/nfua/`, `/usr/bin/`, etc.).
pub fn is_packaged_path(exe_path: Option<&Path>) -> bool {
    match exe_path {
        Some(path) => {
            path.starts_with("/usr/lib/nfua-os")
                || path.starts_with("/usr/lib/nfua")
                || path.starts_with("/usr/libexec/nfua")
                || path.starts_with("/usr/bin")
        }
        None => paths::install_kind() == paths::InstallKind::System,
    }
}

/// Distro defaults for packaged installs when `DISTRO_PICTURE` exists.
pub fn distro_defaults(exe_path: Option<&Path>, picture: Option<&Path>) -> Map<String, Value> {
    let mut out = Map::new();
    let pic = picture.unwrap_or_else(|| Path::new(DISTRO_PICTURE));
    if is_packaged_path(exe_path) && pic.is_file() {
        out.insert("background".into(), Value::String("picture".into()));
        out.insert(
            "picture".into(),
            Value::String(pic.to_string_lossy().into_owned()),
        );
    }
    out
}

/// Normalize a power-profiles-daemon / Power Options plan name.
pub fn normalize_power_plan(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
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
        "performance" => (0, 0, 30, 60),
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

/// Detect whether the machine is currently running on battery power using sysfs
/// (`<dir>/*/type` + `online` / `status`), falling back to AC (`false`) on desktops
/// or when sysfs power supplies are absent.
pub fn is_on_battery_in(sys_power_supply: &Path) -> bool {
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
            "usb" => {
                if fs::read_to_string(p.join("online"))
                    .map(|s| s.trim() == "1")
                    .unwrap_or(false)
                {
                    any_external_online = true;
                }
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

pub fn is_on_battery() -> bool {
    is_on_battery_in(Path::new("/sys/class/power_supply"))
}

fn query_active_profile_on_conn(bus: &zbus::blocking::Connection) -> Option<String> {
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

/// Query active power profile from `power-profiles-daemon` without touching the real
/// system bus inside hidden test sandboxes.
pub fn query_active_power_plan(bus: Option<&zbus::blocking::Connection>) -> Option<String> {
    if let Some(c) = bus {
        return query_active_profile_on_conn(c);
    }
    if in_hidden_test() {
        if let Ok(addr) = env::var("DBUS_SYSTEM_BUS_ADDRESS") {
            let trimmed = addr.trim();
            if !trimmed.is_empty() && !trimmed.contains("/run/dbus") {
                if let Ok(c) = zbus::blocking::connection::Builder::address(trimmed)
                    .and_then(|b| b.build())
                {
                    return query_active_profile_on_conn(&c);
                }
            }
        }
        return None;
    }
    let conn = if let Ok(addr) = env::var("DBUS_SYSTEM_BUS_ADDRESS") {
        let trimmed = addr.trim();
        if !trimmed.is_empty() {
            zbus::blocking::connection::Builder::address(trimmed)
                .and_then(|b| b.build())
                .ok()?
        } else {
            zbus::blocking::Connection::system().ok()?
        }
    } else {
        zbus::blocking::Connection::system().ok()?
    };
    query_active_profile_on_conn(&conn)
}

/// Return `true` when Power Options currently suppresses idle locking:
/// - `presentation_mode` is explicitly enabled, OR
/// - The effective active power plan has BOTH display-off == Never (0) AND sleep == Never (0)
///   for the current power source (AC vs battery), following `nfua-power`'s exact precedence:
///   `plan_timeouts.<plan>.<key>` -> top-level `<key>` -> built-in plan default.
pub fn power_suppresses_idle_lock(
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

/// True when the user explicitly configured `"idle_minutes"` in `lockscreen/config.json`.
pub fn idle_minutes_is_explicit(cfg_path: &Path) -> bool {
    config::read(cfg_path).contains_key("idle_minutes")
}

/// Pure, deterministic computation of effective idle-lock minutes:
/// 1. Explicit `"idle_minutes"` in `lockscreen/config.json` ALWAYS wins (`0` = never, `N` = N min).
/// 2. Live USB session -> `0`.
/// 3. Power Options (`power/config.json` + active plan + AC/battery) set to Never (both display-off
///    and sleep == 0, or `presentation_mode == true`) -> `0`.
/// 4. Safe default -> `10`.
pub fn effective_idle_minutes_with(
    cfg_path: &Path,
    power_cfg_path: &Path,
    active_plan: Option<&str>,
    on_battery: bool,
    live_session: bool,
) -> i64 {
    let raw = config::read(cfg_path);
    if let Some(v) = raw.get("idle_minutes") {
        let spec = KeySpec::int(10, 0, 720, "");
        return spec.effective(Some(v)).as_i64().unwrap_or(10);
    }
    if live_session {
        return 0;
    }
    let pdata = config::read(power_cfg_path);
    if power_suppresses_idle_lock(&pdata, active_plan, on_battery) {
        return 0;
    }
    10
}

/// Compute effective idle-lock minutes dynamically, optionally reusing an existing system D-Bus
/// connection for querying `ActiveProfile`.
pub fn effective_idle_minutes_on_bus(
    cfg_path: &Path,
    bus: Option<&zbus::blocking::Connection>,
) -> i64 {
    let raw = config::read(cfg_path);
    if let Some(v) = raw.get("idle_minutes") {
        let spec = KeySpec::int(10, 0, 720, "");
        return spec.effective(Some(v)).as_i64().unwrap_or(10);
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
    effective_idle_minutes_with(cfg_path, &power_cfg, active_plan, is_on_battery(), live)
}

/// Parse `xset q` stdout: returns `true` when BOTH X11 Screen Saver timeout is `0` (`xset s off`)
/// AND DPMS is disabled (`DPMS is Disabled`) or all DPMS timeouts are `0`.
pub fn parse_xset_q_suppresses_idle(output: &str) -> bool {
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

/// Check live X11 screen saver & DPMS state via `xset q`.
/// Skips when `display_method == "brightness"` (where `nfua-power` disables DPMS even with a
/// positive display-off timeout) or inside hidden tests unless `NFUA_LOCKSCREEN_CHECK_XSET=1`.
pub fn xset_suppresses_idle_lock(power_cfg_path: &Path) -> bool {
    if in_hidden_test() && lock_env_var("CHECK_XSET").as_deref() != Some("1") {
        return false;
    }
    let pdata = config::read(power_cfg_path);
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

/// Load effective settings map (`defaults + distro defaults + user config.json`),
/// optionally reusing a system bus connection for dynamic Power Options inspection.
pub fn load_effective_map_on_bus(
    cfg_path: &Path,
    bus: Option<&zbus::blocking::Connection>,
) -> Map<String, Value> {
    let table = key_table();
    let mut merged = distro_defaults(None, None);
    let user = config::read(cfg_path);
    for (k, v) in user {
        merged.insert(k, v);
    }
    if !merged.contains_key("idle_minutes") {
        merged.insert(
            "idle_minutes".into(),
            Value::from(effective_idle_minutes_on_bus(cfg_path, bus)),
        );
    }
    table.effective(&merged)
}

/// Load effective settings map (`defaults + distro defaults + user config.json`).
pub fn load_effective_map(cfg_path: &Path) -> Map<String, Value> {
    load_effective_map_on_bus(cfg_path, None)
}

/// Load typed `LockConfig` from the active config file.
pub fn load_config() -> LockConfig {
    load_config_from(&config_path())
}

pub fn load_config_from(cfg_path: &Path) -> LockConfig {
    let eff = load_effective_map(cfg_path);
    let def = LockConfig::default();
    LockConfig {
        background: eff
            .get("background")
            .and_then(Value::as_str)
            .unwrap_or(&def.background)
            .to_string(),
        picture: eff
            .get("picture")
            .and_then(Value::as_str)
            .unwrap_or(&def.picture)
            .to_string(),
        slideshow_folder: eff
            .get("slideshow_folder")
            .and_then(Value::as_str)
            .unwrap_or(&def.slideshow_folder)
            .to_string(),
        slideshow_minutes: eff
            .get("slideshow_minutes")
            .and_then(Value::as_i64)
            .unwrap_or(def.slideshow_minutes),
        signin_picture: eff
            .get("signin_picture")
            .and_then(Value::as_bool)
            .unwrap_or(def.signin_picture),
        clock_24h: eff
            .get("clock_24h")
            .and_then(Value::as_bool)
            .unwrap_or(def.clock_24h),
        show_date: eff
            .get("show_date")
            .and_then(Value::as_bool)
            .unwrap_or(def.show_date),
        user_picture: eff
            .get("user_picture")
            .and_then(Value::as_str)
            .unwrap_or(&def.user_picture)
            .to_string(),
        smooth_text: eff
            .get("smooth_text")
            .and_then(Value::as_bool)
            .unwrap_or(def.smooth_text),
        show_network: eff
            .get("show_network")
            .and_then(Value::as_bool)
            .unwrap_or(def.show_network),
        show_power: eff
            .get("show_power")
            .and_then(Value::as_bool)
            .unwrap_or(def.show_power),
        show_switch_user: eff
            .get("show_switch_user")
            .and_then(Value::as_bool)
            .unwrap_or(def.show_switch_user),
        idle_minutes: eff
            .get("idle_minutes")
            .and_then(Value::as_i64)
            .unwrap_or(def.idle_minutes),
        signin_idle_seconds: eff
            .get("signin_idle_seconds")
            .and_then(Value::as_i64)
            .unwrap_or(def.signin_idle_seconds),
    }
}

/// Fail-closed "Require a password on wakeup" check (reads Power Options config).
/// ONLY an explicit false/off/0/no disables locking before sleep; any missing/corrupt/unreadable
/// file or invalid value returns `true`.
pub fn wakeup_password_from_path(p: &Path) -> bool {
    let Ok(txt) = fs::read_to_string(p) else {
        return true;
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&txt) else {
        return true;
    };
    match map.get(WAKEUP_KEY) {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "false" | "off" | "0" | "no"
        ),
        Some(Value::Number(n)) => n.as_i64() != Some(0),
        _ => true,
    }
}

pub fn wakeup_password() -> bool {
    wakeup_password_from_path(&power_config_path())
}

/// Format local wall-clock timestamp `YYYY-MM-DD HH:MM:SS`.
pub fn now_text() -> String {
    let mut now: libc::time_t = 0;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::time(&mut now);
        libc::localtime_r(&now, &mut tm);
    }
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

/// Best-effort read of `state.json`.
pub fn read_state() -> Map<String, Value> {
    config::read(&state_path())
}

/// Best-effort atomic patch to `state.json` (never panics or blocks locking on full disk).
pub fn write_state_patch(patch: Map<String, Value>) -> bool {
    config::merge_write(&state_path(), &patch, &[], true).is_ok()
}

pub fn was_locked_path(create: bool) -> PathBuf {
    state_dir(create).join("was-locked")
}

pub fn was_locked_runtime_compat_path() -> PathBuf {
    runtime_dir().join("was-locked")
}

/// Atomically persist the `was-locked` marker with `0600` + fsync before power actions.
pub fn mark_was_locked() -> bool {
    let p = was_locked_path(true);
    let tmp = p.with_extension(format!("tmp.{}", std::process::id()));
    let res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        f.write_all(format!("{}\n", now_text()).as_bytes())?;
        let _ = f.sync_all();
        drop(f);
        fs::rename(&tmp, &p)?;
        if let Some(parent) = p.parent() {
            if let Ok(dir) = fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.is_ok()
}

pub fn has_was_locked() -> bool {
    was_locked_path(false).exists() || was_locked_runtime_compat_path().exists()
}

pub fn clear_was_locked() -> bool {
    let r1 = match fs::remove_file(was_locked_path(false)) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    };
    let _ = fs::remove_file(was_locked_runtime_compat_path());
    r1
}

/// Current user display name (GECOS first field, falling back to login name).
pub fn current_user_name() -> String {
    if let Ok(over) = env::var("NFUA_LOCK_USER_NAME") {
        if !over.trim().is_empty() {
            return over.trim().to_string();
        }
    }
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() {
            if !(*pw).pw_gecos.is_null() {
                let gecos = std::ffi::CStr::from_ptr((*pw).pw_gecos)
                    .to_string_lossy()
                    .into_owned();
                let full = gecos.split(',').next().unwrap_or("").trim().to_string();
                if !full.is_empty() {
                    return full;
                }
            }
            if !(*pw).pw_name.is_null() {
                let name = std::ffi::CStr::from_ptr((*pw).pw_name)
                    .to_string_lossy()
                    .into_owned();
                if !name.is_empty() {
                    return name;
                }
            }
        }
    }
    env::var("USER").unwrap_or_else(|_| "User".to_string())
}

// ---------------------------------------------------------------------------
// XKB layout labels & catalog (matching `settings.py:LAYOUT_LABELS` + evdev.xml)
// ---------------------------------------------------------------------------

pub fn builtin_layout_label(code: &str) -> Option<&'static str> {
    match code.trim().to_ascii_lowercase().as_str() {
        "us" | "gb" => Some("ENG"),
        "ua" => Some("УКР"),
        "ru" => Some("RUS"),
        "de" => Some("DEU"),
        "fr" => Some("FRA"),
        "pl" => Some("POL"),
        _ => None,
    }
}

/// Parse short descriptions from `/usr/share/X11/xkb/rules/evdev.xml` (lightweight tag scan).
pub fn load_evdev_short_map(xml_path: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(text) = fs::read_to_string(xml_path) else {
        return map;
    };
    let mut pos = 0usize;
    while let Some(rel) = text[pos..].find("<layout>") {
        let start = pos + rel;
        let Some(end_rel) = text[start..].find("</layout>") else {
            break;
        };
        let block = &text[start..start + end_rel];
        pos = start + end_rel + 9;
        if let Some(cfg_s) = block.find("<configItem>") {
            if let Some(cfg_e) = block[cfg_s..].find("</configItem>") {
                let cfg = &block[cfg_s..cfg_s + cfg_e];
                if let Some(name) = extract_xml_tag(cfg, "name") {
                    if let Some(short) = extract_xml_tag(cfg, "shortDescription") {
                        if !short.is_empty() {
                            map.insert(name, short);
                        }
                    }
                }
            }
        }
    }
    map
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let s = xml.find(&open)? + open.len();
    let e = xml[s..].find(&close)?;
    Some(xml[s..s + e].trim().to_string())
}

pub fn layout_label(code: &str, evdev_short: Option<&HashMap<String, String>>) -> String {
    let c = code.trim();
    if c.is_empty() {
        return String::new();
    }
    if let Some(fixed) = builtin_layout_label(c) {
        return fixed.to_string();
    }
    if let Some(map) = evdev_short {
        if let Some(short) = map.get(c) {
            let trimmed: String = short.trim().chars().take(3).collect();
            if !trimmed.is_empty() {
                return trimmed.to_uppercase();
            }
        }
    }
    c.chars().take(3).collect::<String>().to_uppercase()
}

/// Query active XKB layouts via `setxkbmap -query`, defaulting to `["us"]`.
pub fn query_xkb_layouts(display: Option<&str>) -> Vec<String> {
    let mut cmd = Command::new("setxkbmap");
    cmd.arg("-query")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    if let Some(d) = display {
        cmd.env("DISPLAY", d);
    }
    if let Ok(out) = cmd.output() {
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("layout:") {
                let list: Vec<String> = rest
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                if !list.is_empty() {
                    return list;
                }
            }
        }
    }
    vec!["us".to_string()]
}

/// File signature `(mtime_ns, size)` for quick config reload checks.
pub fn file_signature(path: &Path) -> Option<(i64, i64, u64)> {
    let md = fs::metadata(path).ok()?;
    use std::os::unix::fs::MetadataExt;
    Some((md.mtime(), md.mtime_nsec(), md.len()))
}
