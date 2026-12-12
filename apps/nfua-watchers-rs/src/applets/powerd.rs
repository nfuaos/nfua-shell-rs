//! `nfua-powerd-rs`: Drop-in Rust power-button, lid, & logind inhibitor daemon
//! replacing `nfua-power/daemon.py` with zero PyGObject/GLib overhead.
//!
//! Safety guarantees:
//! - Holds `org.freedesktop.login1.Manager.Inhibit` for
//!   `handle-power-key:handle-suspend-key:handle-hibernate-key:handle-lid-switch`
//!   (`block`) for its entire lifetime (keeps the returned `OwnedFd` open, `O_CLOEXEC`)
//!   and auto-reacquires if `org.freedesktop.login1` restarts (`NameOwnerChanged`).
//! - Refuses the real system bus when `NFUA_COMMON_HIDDEN=1` and
//!   `DBUS_SYSTEM_BUS_ADDRESS` is unset (never touches live logind in tests).
//! - Yields power/lid actions to `xfce4-power-manager` if it still holds the key inhibitor.
//! - Event-driven XInput2 raw ACPI button watcher (only `Power Button` / `Sleep Button`
//!   devices — ordinary typing never wakes the daemon: 0.00% idle CPU).

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::paths;
use crate::{
    app_dir_path, connect_system_safe, format_local_hms, in_hidden_test, is_live_session,
    name_owner_rule, peer_is_automation, push_server_fds, send_notification, signal_rule,
    spawn_signal_fanin, which_exe, SignalPipe,
};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::env;
use std::ffi::{CStr, CString};
use std::fs;
use std::io;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedFd as ZOwnedFd, OwnedValue};

const APP: &str = "nfua-power";
const ID: &str = "power";
const XFPM: &str = "xfce4-power-manager";
const KEYS_WHAT: &str = "handle-power-key:handle-suspend-key:handle-hibernate-key:handle-lid-switch";
const WHY: &str = "Power Options handles the power and sleep buttons";
const IDLE_WHY: &str = "Presentation mode: the PC is set never to sleep";
const UP_DEST: &str = "org.freedesktop.UPower";
const UP_PATH: &str = "/org/freedesktop/UPower";
const UP_DISPLAY: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
const PPD_DEST: &str = "org.freedesktop.UPower.PowerProfiles";
const PPD_PATH: &str = "/org/freedesktop/UPower/PowerProfiles";
const PPD_LEGACY_DEST: &str = "net.hadess.PowerProfiles";
const PPD_LEGACY_PATH: &str = "/net/hadess/PowerProfiles";
const TIMEOUT_KEYS: &[&str] = &[
    "display_off",
    "display_off_battery",
    "sleep_after",
    "sleep_after_battery",
];
const PLANS: &[&str] = &["power-saver", "balanced", "performance", "max-performance"];

const HELP: &str = "\
nfua-powerd-rs: drop-in Rust resident power-button & logind inhibitor handler.

    nfua-powerd-rs [--daemon]       run the resident power handler
    nfua-powerd-rs --status         print JSON status (read-only)
    nfua-powerd-rs --get KEY        print effective setting value as JSON
    nfua-powerd-rs --set K=V ...    validate and write setting(s)
    nfua-powerd-rs --keys [--json]  list settings table or JSON schema
    nfua-powerd-rs --quit           stop the running handler cleanly";

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    let actions = &["nothing", "sleep", "hibernate", "shutdown", "display_off", "ask"];
    let lid_actions = &["nothing", "sleep", "hibernate", "shutdown", "display_off"];
    t.insert("button", KeySpec::word("ask", actions, "what pressing the power button does"));
    t.insert("button_battery", KeySpec::word("ask", actions, "power button on battery"));
    t.insert("sleep_button", KeySpec::word("sleep", actions, "what pressing the sleep button does"));
    t.insert("sleep_button_battery", KeySpec::word("sleep", actions, "sleep button on battery"));
    t.insert("lid", KeySpec::word("sleep", lid_actions, "what closing the lid does"));
    t.insert("lid_battery", KeySpec::word("sleep", lid_actions, "closing the lid on battery"));
    t.insert("display_off", KeySpec::int(0, 0, 1440, "minutes until display turns off (0 = Never)"));
    t.insert("display_off_battery", KeySpec::int(5, 0, 1440, "display off on battery (minutes)"));
    t.insert("sleep_after", KeySpec::int(0, 0, 1440, "minutes of idle until sleep (0 = Never)"));
    t.insert("sleep_after_battery", KeySpec::int(15, 0, 1440, "idle sleep on battery (minutes)"));
    t.insert("display_method", KeySpec::word("dpms", &["dpms", "brightness"], "how the display is turned off"));
    t.insert("saver_threshold", KeySpec::int(20, 0, 100, "battery saver threshold percentage (0 = Never)"));
    t.insert("wakeup_password", KeySpec::bool(true, "require password on wakeup"));
    t.insert("ac_battery_auto_profile", KeySpec::bool(false, "auto switch power profile on AC/battery"));
    t.insert("fan_boost", KeySpec::word("auto", &["auto", "on", "off"], "verified hwmon fan boost"));
    t.insert(
        "vendor_fan_mode",
        KeySpec::word("auto", &["auto", "normal", "silent", "performance", "no-noise"], "vendor laptop fan mode"),
    );
    t.insert("theme", KeySpec::word("follow", &["follow", "dark", "light"], "Power Options window look"));
    t
}

fn config_path() -> PathBuf {
    app_dir_path(paths::XdgKind::Config, ID).join("config.json")
}

fn socket_path() -> PathBuf {
    if let Ok(s) = env::var("NFUA_POWER_SOCKET") {
        if !s.is_empty() {
            return PathBuf::from(s);
        }
    }
    ipc::socket_path(APP, false)
}

fn normalize_plan(raw: Option<&str>) -> Option<&'static str> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "power-saver" | "power_saver" | "saver" => Some("power-saver"),
        "balanced" => Some("balanced"),
        "performance" | "high-performance" => Some("performance"),
        "max" | "max-performance" | "max_performance" | "maximum" | "maximum-performance"
        | "ultimate" | "ultimate-performance" => Some("max-performance"),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 3-tier cooling sync (ACPI platform_profile, hwmon pwm*_enable, vendor fan)
// & PowerProfiles D-Bus query
// ---------------------------------------------------------------------------

fn in_automation_write_gate() -> bool {
    if env::var("NFUA_ALLOW_AUTOMATION_WRITE").ok().as_deref() == Some("1") {
        return false;
    }
    env::vars_os().any(|(k, v)| {
        (!v.is_empty() && k == "NFUA_AUTOMATION")
            || nfua_common_rs::agent_gate::is_agent_env_pair(k.as_encoded_bytes(), v.as_encoded_bytes())
    })
}

fn cooling_sysroot(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    env::var_os("NFUA_POWER_SYSROOT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn cooling_profile_for_plan(plan: &str, choices: &[String]) -> Option<String> {
    let cands: &[&str] = match plan {
        "performance" | "max-performance" => &["performance"],
        "balanced" => &["balanced"],
        "power-saver" => &["low-power", "quiet"],
        _ => &[],
    };
    for &c in cands {
        if choices.iter().any(|x| x == c) {
            return Some(c.to_string());
        }
    }
    None
}

fn plan_to_lg_fan_mode(plan: &str) -> Option<u32> {
    match plan {
        "balanced" => Some(0),
        "power-saver" => Some(1),
        "performance" | "max-performance" => Some(2),
        _ => None,
    }
}

fn read_platform_profile(explicit_root: Option<&Path>) -> Option<String> {
    let p = cooling_sysroot(explicit_root).join("sys/firmware/acpi/platform_profile");
    fs::read_to_string(p)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn sync_cooling_for_plan(
    plan: &str,
    explicit_root: Option<&Path>,
    fan_boost: &str,
    vendor_mode: &str,
) -> Value {
    let root = cooling_sysroot(explicit_root);
    let gate = in_automation_write_gate();
    let mut out = Map::new();

    // Tier 1: ACPI platform_profile
    let acpi_dir = root.join("sys/firmware/acpi");
    let choices: Vec<String> = fs::read_to_string(acpi_dir.join("platform_profile_choices"))
        .map(|s| s.split_whitespace().map(String::from).collect())
        .unwrap_or_default();
    if let Some(target) = cooling_profile_for_plan(plan, &choices) {
        if gate {
            out.insert(
                "platform_profile".into(),
                json!({"ok": false, "target": target, "skipped": "automation"}),
            );
        } else {
            let p = acpi_dir.join("platform_profile");
            let ok = fs::write(&p, format!("{target}\n")).is_ok();
            out.insert(
                "platform_profile".into(),
                json!({"ok": ok, "target": target}),
            );
        }
    }

    // Tier 2: hwmon pwm*_enable
    let boost_on = match fan_boost {
        "on" => Some(true),
        "off" => Some(false),
        "auto" => Some(plan == "max-performance"),
        _ => None,
    };
    if let Some(want_boost) = boost_on {
        let hw_root = root.join("sys/class/hwmon");
        let mut touched = 0u32;
        if let Ok(rd) = fs::read_dir(&hw_root) {
            for ent in rd.flatten() {
                let p = ent.path();
                let Ok(files) = fs::read_dir(&p) else { continue };
                for f in files.flatten() {
                    let fname = f.file_name();
                    let Some(s) = fname.to_str() else { continue };
                    if s.starts_with("pwm") && s.ends_with("_enable") && !gate {
                        let val = if want_boost { "0\n" } else { "2\n" };
                        if fs::write(f.path(), val).is_ok() {
                            touched += 1;
                        }
                    }
                }
            }
        }
        out.insert(
            "fan_boost".into(),
            json!({"want": want_boost, "updated": touched, "gated": gate}),
        );
    }

    // Tier 3: vendor lg-laptop fan_mode
    let lg_path = root.join("sys/devices/platform/lg-laptop/fan_mode");
    if lg_path.exists() {
        let mode = match vendor_mode {
            "normal" => Some(0u32),
            "silent" => Some(1),
            "performance" => Some(2),
            "no-noise" => Some(3),
            "auto" => plan_to_lg_fan_mode(plan),
            _ => None,
        };
        if let Some(m) = mode {
            let ok = if gate {
                false
            } else {
                fs::write(&lg_path, format!("{m}\n")).is_ok()
            };
            out.insert("vendor_fan".into(), json!({"ok": ok, "mode": m, "gated": gate}));
        }
    }

    Value::Object(out)
}

fn query_ppd_active_profile(bus: &Connection) -> Option<String> {
    for (dest, path, iface) in [
        (PPD_DEST, PPD_PATH, PPD_DEST),
        (PPD_LEGACY_DEST, PPD_LEGACY_PATH, PPD_LEGACY_DEST),
    ] {
        if let Ok(rep) = bus.call_method(
            Some(dest),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(iface, "ActiveProfile"),
        ) {
            if let Ok(val) = rep.body().deserialize::<OwnedValue>() {
                if let Ok(s) = String::try_from(val) {
                    if let Some(norm) = normalize_plan(Some(&s)) {
                        return Some(norm.to_string());
                    }
                }
            }
        }
    }
    None
}

fn map_docked_lid_rule(rule: &str) -> &'static str {
    match rule {
        "suspend" | "hybrid-sleep" | "suspend-then-hibernate" => "sleep",
        "hibernate" => "hibernate",
        "poweroff" => "shutdown",
        _ => "nothing",
    }
}

// ---------------------------------------------------------------------------
// Minimal zero-polling XInput2 raw ACPI button watcher (`Power Button` / `Sleep Button`)
// ---------------------------------------------------------------------------

#[repr(C)]
struct XGenericEventCookie {
    event_type: libc::c_int,
    serial: libc::c_ulong,
    send_event: libc::c_int,
    display: *mut libc::c_void,
    extension: libc::c_int,
    evtype: libc::c_int,
    cookie: libc::c_uint,
    data: *mut libc::c_void,
}

#[repr(C)]
struct XIValuatorState {
    mask_len: libc::c_int,
    mask: *mut u8,
    values: *mut f64,
}

#[repr(C)]
struct XIRawEvent {
    event_type: libc::c_int,
    serial: libc::c_ulong,
    send_event: libc::c_int,
    display: *mut libc::c_void,
    extension: libc::c_int,
    evtype: libc::c_int,
    time: libc::c_ulong,
    deviceid: libc::c_int,
    sourceid: libc::c_int,
    detail: libc::c_int,
    flags: libc::c_int,
    valuators: XIValuatorState,
    raw_values: *mut f64,
}

#[repr(C)]
struct XIEventMask {
    deviceid: libc::c_int,
    mask_len: libc::c_int,
    mask: *mut u8,
}

#[repr(C)]
struct XIDeviceInfo {
    deviceid: libc::c_int,
    name: *const libc::c_char,
    device_use: libc::c_int,
    attachment: libc::c_int,
    enabled: libc::c_int,
    num_classes: libc::c_int,
    classes: *mut libc::c_void,
}

struct XButtonWatcher {
    dpy: *mut libc::c_void,
    root: libc::c_ulong,
    fd: RawFd,
    xi_opcode: libc::c_int,
    devices: HashMap<i32, String>,
    xpending: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
    xnext: unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_long) -> libc::c_int,
    xflush: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
    xget_data: unsafe extern "C" fn(*mut libc::c_void, *mut XGenericEventCookie) -> libc::c_int,
    xfree_data: unsafe extern "C" fn(*mut libc::c_void, *mut XGenericEventCookie),
    xkb_keysym: unsafe extern "C" fn(*mut libc::c_void, u8, libc::c_int, libc::c_int) -> libc::c_ulong,
    xi_query_dev: unsafe extern "C" fn(*mut libc::c_void, libc::c_int, *mut libc::c_int) -> *mut XIDeviceInfo,
    xi_free_dev: unsafe extern "C" fn(*mut XIDeviceInfo),
    xi_select: unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong, *mut XIEventMask, libc::c_int) -> libc::c_int,
    xclose: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
    _x11_h: *mut libc::c_void,
    _xi_h: *mut libc::c_void,
}

impl XButtonWatcher {
    fn device_patterns() -> Vec<String> {
        if let Ok(raw) = env::var("NFUA_POWER_KEY_DEVICES") {
            let v: Vec<String> = raw
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            if !v.is_empty() {
                return v;
            }
        }
        vec!["power button".into(), "sleep button".into()]
    }

    fn open() -> Option<Self> {
        env::var("DISPLAY").ok().filter(|s| !s.is_empty())?;
        unsafe {
            let x11_name = CString::new("libX11.so.6").ok()?;
            let xi_name = CString::new("libXi.so.6").ok()?;
            let x11_h = libc::dlopen(x11_name.as_ptr(), libc::RTLD_LAZY);
            if x11_h.is_null() {
                return None;
            }
            let xi_h = libc::dlopen(xi_name.as_ptr(), libc::RTLD_LAZY);
            if xi_h.is_null() {
                libc::dlclose(x11_h);
                return None;
            }
            macro_rules! sym {
                ($h:expr, $n:expr) => {{
                    let p = libc::dlsym($h, $n.as_ptr());
                    if p.is_null() {
                        libc::dlclose(xi_h);
                        libc::dlclose(x11_h);
                        return None;
                    }
                    p
                }};
            }
            let xopen: unsafe extern "C" fn(*const libc::c_char) -> *mut libc::c_void =
                std::mem::transmute(sym!(x11_h, c"XOpenDisplay"));
            let xclose: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int =
                std::mem::transmute(sym!(x11_h, c"XCloseDisplay"));
            let xconn: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int =
                std::mem::transmute(sym!(x11_h, c"XConnectionNumber"));
            let xroot: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_ulong =
                std::mem::transmute(sym!(x11_h, c"XDefaultRootWindow"));
            let xqext: unsafe extern "C" fn(
                *mut libc::c_void,
                *const libc::c_char,
                *mut libc::c_int,
                *mut libc::c_int,
                *mut libc::c_int,
            ) -> libc::c_int = std::mem::transmute(sym!(x11_h, c"XQueryExtension"));
            let xpending: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int =
                std::mem::transmute(sym!(x11_h, c"XPending"));
            let xnext: unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_long) -> libc::c_int =
                std::mem::transmute(sym!(x11_h, c"XNextEvent"));
            let xflush: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int =
                std::mem::transmute(sym!(x11_h, c"XFlush"));
            let xget_data: unsafe extern "C" fn(
                *mut libc::c_void,
                *mut XGenericEventCookie,
            ) -> libc::c_int = std::mem::transmute(sym!(x11_h, c"XGetEventData"));
            let xfree_data: unsafe extern "C" fn(*mut libc::c_void, *mut XGenericEventCookie) =
                std::mem::transmute(sym!(x11_h, c"XFreeEventData"));
            let xkb_keysym: unsafe extern "C" fn(
                *mut libc::c_void,
                u8,
                libc::c_int,
                libc::c_int,
            ) -> libc::c_ulong = std::mem::transmute(sym!(x11_h, c"XkbKeycodeToKeysym"));
            let xi_qver: unsafe extern "C" fn(
                *mut libc::c_void,
                *mut libc::c_int,
                *mut libc::c_int,
            ) -> libc::c_int = std::mem::transmute(sym!(xi_h, c"XIQueryVersion"));
            let xi_query_dev: unsafe extern "C" fn(
                *mut libc::c_void,
                libc::c_int,
                *mut libc::c_int,
            ) -> *mut XIDeviceInfo = std::mem::transmute(sym!(xi_h, c"XIQueryDevice"));
            let xi_free_dev: unsafe extern "C" fn(*mut XIDeviceInfo) =
                std::mem::transmute(sym!(xi_h, c"XIFreeDeviceInfo"));
            let xi_select: unsafe extern "C" fn(
                *mut libc::c_void,
                libc::c_ulong,
                *mut XIEventMask,
                libc::c_int,
            ) -> libc::c_int = std::mem::transmute(sym!(xi_h, c"XISelectEvents"));

            let dpy = xopen(std::ptr::null());
            if dpy.is_null() {
                libc::dlclose(xi_h);
                libc::dlclose(x11_h);
                return None;
            }
            let (mut op, mut ev, mut err) = (0, 0, 0);
            if xqext(dpy, c"XInputExtension".as_ptr(), &mut op, &mut ev, &mut err) == 0 {
                xclose(dpy);
                libc::dlclose(xi_h);
                libc::dlclose(x11_h);
                return None;
            }
            let (mut maj, mut min) = (2, 2);
            if xi_qver(dpy, &mut maj, &mut min) != 0 {
                xclose(dpy);
                libc::dlclose(xi_h);
                libc::dlclose(x11_h);
                return None;
            }
            let root = xroot(dpy);
            let fd = xconn(dpy);
            let mut w = Self {
                dpy,
                root,
                fd,
                xi_opcode: op,
                devices: HashMap::new(),
                xpending,
                xnext,
                xflush,
                xget_data,
                xfree_data,
                xkb_keysym,
                xi_query_dev,
                xi_free_dev,
                xi_select,
                xclose,
                _x11_h: x11_h,
                _xi_h: xi_h,
            };
            w.select_devices();
            Some(w)
        }
    }

    fn select_devices(&mut self) {
        const XI_ALL_DEVICES: libc::c_int = 0;
        const XI_SLAVE_KEYBOARD: libc::c_int = 4;
        const XI_FLOATING_SLAVE: libc::c_int = 5;
        const XI_HIERARCHY_CHANGED: usize = 11;
        const XI_RAW_KEY_PRESS: usize = 13;

        let pats = Self::device_patterns();
        self.devices.clear();
        unsafe {
            let mut n: libc::c_int = 0;
            let info = (self.xi_query_dev)(self.dpy, XI_ALL_DEVICES, &mut n);
            if !info.is_null() && n > 0 {
                for i in 0..(n as isize) {
                    let d = &*info.offset(i);
                    if d.device_use == XI_SLAVE_KEYBOARD || d.device_use == XI_FLOATING_SLAVE {
                        let name = if d.name.is_null() {
                            String::new()
                        } else {
                            CStr::from_ptr(d.name).to_string_lossy().into_owned()
                        };
                        let low = name.to_ascii_lowercase();
                        if pats.iter().any(|p| low.contains(p)) {
                            self.devices.insert(d.deviceid, name);
                        }
                    }
                }
                (self.xi_free_dev)(info);
            }

            let mut bufs: Vec<[u8; 4]> = Vec::with_capacity(self.devices.len() + 1);
            let mut dev_ids: Vec<libc::c_int> = Vec::with_capacity(self.devices.len() + 1);

            let mut hmask = [0u8; 4];
            hmask[XI_HIERARCHY_CHANGED >> 3] |= 1u8 << (XI_HIERARCHY_CHANGED & 7);
            bufs.push(hmask);
            dev_ids.push(XI_ALL_DEVICES);

            let mut sorted: Vec<i32> = self.devices.keys().copied().collect();
            sorted.sort_unstable();
            for dev in sorted {
                let mut rmask = [0u8; 4];
                rmask[XI_RAW_KEY_PRESS >> 3] |= 1u8 << (XI_RAW_KEY_PRESS & 7);
                bufs.push(rmask);
                dev_ids.push(dev);
            }

            let mut masks: Vec<XIEventMask> = dev_ids
                .iter()
                .zip(bufs.iter_mut())
                .map(|(&id, buf)| XIEventMask {
                    deviceid: id,
                    mask_len: 4,
                    mask: buf.as_mut_ptr(),
                })
                .collect();
            (self.xi_select)(self.dpy, self.root, masks.as_mut_ptr(), masks.len() as libc::c_int);
            (self.xflush)(self.dpy);
        }
    }

    fn drain_events(&mut self) -> Vec<(&'static str, String)> {
        const GENERIC_EVENT: libc::c_int = 35;
        const XI_HIERARCHY_CHANGED: libc::c_int = 11;
        const XI_RAW_KEY_PRESS: libc::c_int = 13;

        let mut out = Vec::new();
        let mut need_reselect = false;
        unsafe {
            let mut ev_buf = [0 as libc::c_long; 24];
            while (self.xpending)(self.dpy) > 0 {
                (self.xnext)(self.dpy, ev_buf.as_mut_ptr());
                let ev_type = *(ev_buf.as_ptr() as *const libc::c_int);
                if ev_type != GENERIC_EVENT {
                    continue;
                }
                let cookie_ptr = ev_buf.as_mut_ptr() as *mut XGenericEventCookie;
                if (*cookie_ptr).extension != self.xi_opcode {
                    continue;
                }
                if (self.xget_data)(self.dpy, cookie_ptr) == 0 {
                    continue;
                }
                let evtype = (*cookie_ptr).evtype;
                if evtype == XI_RAW_KEY_PRESS && !(*cookie_ptr).data.is_null() {
                    let raw = &*((*cookie_ptr).data as *const XIRawEvent);
                    if self.devices.contains_key(&raw.deviceid)
                        || self.devices.contains_key(&raw.sourceid)
                    {
                        let sym = (self.xkb_keysym)(self.dpy, (raw.detail & 0xff) as u8, 0, 0);
                        let key_name = match sym {
                            0x1008_FF2A => Some("power"),
                            0x1008_FF2F | 0x1008_FFA7 => Some("sleep"),
                            0x1008_FFA8 => Some("hibernate"),
                            _ => None,
                        };
                        if let Some(k) = key_name {
                            let dev = if raw.sourceid != 0 {
                                raw.sourceid
                            } else {
                                raw.deviceid
                            };
                            out.push((k, format!("xi:{dev}")));
                        }
                    }
                } else if evtype == XI_HIERARCHY_CHANGED {
                    need_reselect = true;
                }
                (self.xfree_data)(self.dpy, cookie_ptr);
            }
        }
        if need_reselect {
            self.select_devices();
        }
        out
    }

    fn devices_json(&self) -> Map<String, Value> {
        self.devices
            .iter()
            .map(|(k, v)| (k.to_string(), json!(v)))
            .collect()
    }
}

impl Drop for XButtonWatcher {
    fn drop(&mut self) {
        unsafe {
            if !self.dpy.is_null() {
                (self.xclose)(self.dpy);
            }
            libc::dlclose(self._xi_h);
            libc::dlclose(self._x11_h);
        }
    }
}

// ---------------------------------------------------------------------------
// UPower & logind helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct UpowerState {
    reachable: bool,
    lid_present: bool,
    lid_closed: bool,
    on_battery: bool,
    battery_present: bool,
    battery_percent: Option<f64>,
    battery_warning: String,
}

impl UpowerState {
    fn is_laptop(&self) -> bool {
        self.lid_present || self.battery_present
    }
    fn effective_on_battery(&self) -> bool {
        self.on_battery && self.is_laptop()
    }
    fn battery_json(&self) -> Value {
        json!({
            "present": self.battery_present,
            "percent": self.battery_percent,
            "warning": if self.battery_warning.is_empty() { "none" } else { &self.battery_warning },
        })
    }
    fn to_json(&self) -> Value {
        json!({
            "reachable": self.reachable,
            "lid_present": self.lid_present,
            "lid_closed": self.lid_closed,
            "on_battery": self.on_battery,
            "battery": self.battery_json(),
        })
    }
}

fn query_upower(bus: &Connection) -> UpowerState {
    let mut out = UpowerState {
        battery_warning: "none".into(),
        ..Default::default()
    };
    let Ok(reply) = bus.call_method(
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

    if let Ok(drep) = bus.call_method(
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
            if present && dev_type == 2 {
                out.battery_present = true;
                out.battery_percent = dprops
                    .get("Percentage")
                    .and_then(|v| f64::try_from(v).ok())
                    .map(|p| (p * 10.0).round() / 10.0);
                let warn = dprops
                    .get("WarningLevel")
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                out.battery_warning = match warn {
                    3 => "low",
                    4 => "critical",
                    5 => "action",
                    _ => "none",
                }
                .into();
            }
        }
    }
    out
}

fn take_logind_inhibit(bus: &Connection, what: &str, why: &str, mode: &str) -> Result<ZOwnedFd, String> {
    let reply = bus
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "Inhibit",
            &(what, APP, why, mode),
        )
        .map_err(|e| format!("Inhibit({what}) failed: {e}"))?;
    reply
        .body()
        .deserialize::<ZOwnedFd>()
        .map_err(|e| format!("Inhibit fd decode failed: {e}"))
}

fn list_logind_inhibitors(bus: &Connection) -> Vec<(String, String, String, String, u32, u32)> {
    let Ok(reply) = bus.call_method(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1",
        Some("org.freedesktop.login1.Manager"),
        "ListInhibitors",
        &(),
    ) else {
        return Vec::new();
    };
    reply.body().deserialize().unwrap_or_default()
}

fn logind_has_inhibitor(bus: &Connection) -> bool {
    let rows = list_logind_inhibitors(bus);
    let me = std::process::id();
    rows.iter().any(|(what, who, _why, mode, _uid, pid)| {
        who == APP
            && mode == "block"
            && what.contains("handle-power-key")
            && (*pid == me || in_hidden_test())
    })
}

fn logind_xfpm_active(bus: &Connection) -> bool {
    list_logind_inhibitors(bus).iter().any(|(what, who, _why, mode, _uid, _pid)| {
        who == XFPM && mode == "block" && what.contains("handle-power-key")
    })
}

fn logind_prop_bool(bus: &Connection, prop: &str) -> bool {
    bus.call_method(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1",
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &("org.freedesktop.login1.Manager", prop),
    )
    .ok()
    .and_then(|r| r.body().deserialize::<OwnedValue>().ok())
    .and_then(|v| bool::try_from(&v).ok())
    .unwrap_or(false)
}

fn logind_prop_str(bus: &Connection, prop: &str) -> Option<String> {
    bus.call_method(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1",
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &("org.freedesktop.login1.Manager", prop),
    )
    .ok()
    .and_then(|r| r.body().deserialize::<OwnedValue>().ok())
    .and_then(|v| String::try_from(v).ok())
}

fn spawn_detached(program: &str, args: &[&str]) -> (bool, String) {
    let Some(exe) = which_exe(program) else {
        return (false, format!("{program} not found"));
    };
    let mut cmd = Command::new(&exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match paths::spawn_reaped(&mut cmd) {
        Ok(_) => (true, format!("{program} {}", args.join(" ")).trim().to_string()),
        Err(e) => (false, e.to_string()),
    }
}

fn run_quiet(program: &str, args: &[&str]) -> (bool, String) {
    let Some(exe) = which_exe(program) else {
        return (false, format!("{program} not found"));
    };
    match Command::new(&exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let msg = if err.is_empty() {
                format!("{program} {}", args.join(" ")).trim().to_string()
            } else {
                err.chars().take(200).collect()
            };
            (out.status.success(), msg)
        }
        Err(e) => (false, e.to_string()),
    }
}

struct DaemonState {
    started: Instant,
    live: bool,
    cfg_data: Map<String, Value>,
    keys_fd: Option<ZOwnedFd>,
    idle_fd: Option<ZOwnedFd>,
    upower: UpowerState,
    active_plan: String,
    lid_display_off: bool,
    key_devices: Map<String, Value>,
    last_press: HashMap<String, Instant>,
    presses: Vec<Value>,
    lid_events: Vec<Value>,
    warned: Vec<String>,
    errors: Vec<Value>,
    xset_applied: Option<String>,
    last_cooling_key: Option<(String, String, String)>,
    cooling_sync: Value,
    resumes: u64,
    last_resume: Option<String>,
}

impl DaemonState {
    fn push_error(&mut self, text: impl Into<String>) {
        self.errors.push(json!({
            "time": format_local_hms(),
            "text": text.into(),
        }));
        if self.errors.len() > 10 {
            let drain = self.errors.len() - 10;
            self.errors.drain(0..drain);
        }
    }

    fn effective_settings(&self, table: &KeyTable) -> Map<String, Value> {
        table.effective(&self.cfg_data)
    }

    fn display_method_in_force(&self, table: &KeyTable) -> &'static str {
        let eff = self.effective_settings(table);
        let dm = eff.get("display_method").and_then(Value::as_str).unwrap_or("dpms");
        let has_override = env::var("NFUA_POWER_OVERRIDE_DISPLAY_OFF")
            .ok()
            .filter(|s| !s.is_empty())
            .is_some()
            || which_exe("screen-off-keyonly").is_some();
        if dm == "brightness" && has_override {
            "brightness"
        } else {
            "dpms"
        }
    }

    fn perform_action(&mut self, action: &str, table: &KeyTable, bus: Option<&Connection>) -> (bool, String) {
        match action {
            "nothing" => (true, "nothing".into()),
            "ask" => {
                if let Ok(ovr) = env::var("NFUA_POWER_OVERRIDE_ASK") {
                    if !ovr.is_empty() {
                        return spawn_detached(&ovr, &[]);
                    }
                }
                if in_hidden_test() {
                    return (true, "ask".into());
                }
                spawn_detached("nfua-taskbar", &["--shutdown-dialog"])
            }
            "display_off" => {
                if let Ok(ovr) = env::var("NFUA_POWER_OVERRIDE_DISPLAY_OFF") {
                    if !ovr.is_empty() {
                        return spawn_detached(&ovr, &[]);
                    }
                }
                if self.display_method_in_force(table) == "brightness"
                    && which_exe("screen-off-keyonly").is_some()
                    && !in_hidden_test()
                {
                    return spawn_detached("screen-off-keyonly", &[]);
                }
                if in_hidden_test() {
                    return (true, "display_off".into());
                }
                run_quiet("xset", &["dpms", "force", "off"])
            }
            "sleep" | "hibernate" => {
                if let Some(b) = bus {
                    let method = if action == "sleep" { "Suspend" } else { "Hibernate" };
                    match b.call_method(
                        Some("org.freedesktop.login1"),
                        "/org/freedesktop/login1",
                        Some("org.freedesktop.login1.Manager"),
                        method,
                        &(false,),
                    ) {
                        Ok(_) => (true, action.into()),
                        Err(e) => (false, format!("{method} failed: {e}")),
                    }
                } else {
                    (false, "logind unavailable".into())
                }
            }
            "shutdown" => {
                if let Ok(ovr) = env::var("NFUA_POWER_OVERRIDE_SHUTDOWN") {
                    if !ovr.is_empty() {
                        return spawn_detached(&ovr, &[]);
                    }
                }
                if in_hidden_test() {
                    return (true, "shutdown".into());
                }
                if which_exe("nfua-power").is_some() {
                    return spawn_detached("nfua-power", &["--countdown"]);
                }
                if let Some(b) = bus {
                    match b.call_method(
                        Some("org.freedesktop.login1"),
                        "/org/freedesktop/login1",
                        Some("org.freedesktop.login1.Manager"),
                        "PowerOff",
                        &(false,),
                    ) {
                        Ok(_) => (true, "logind PowerOff".into()),
                        Err(e) => (false, format!("PowerOff failed: {e}")),
                    }
                } else {
                    (false, "logind unavailable".into())
                }
            }
            other => (false, format!("unknown action {other:?}")),
        }
    }

    fn handle_press(&mut self, which: &str, source: &str, table: &KeyTable, bus: Option<&Connection>) {
        // 1-second debounce per key (matches nfua-power/daemon.py)
        let now = Instant::now();
        let allow_debounce = env::var("NFUA_POWER_TEST_NO_DEBOUNCE").ok().as_deref() != Some("1");
        if let Some(prev) = self.last_press.insert(which.to_string(), now) {
            if allow_debounce && now.duration_since(prev) < Duration::from_secs(1) {
                return;
            }
        }

        let eff = self.effective_settings(table);
        let key = match (which, self.upower.effective_on_battery()) {
            ("power", true) => "button_battery",
            ("power", false) => "button",
            ("sleep" | "hibernate", true) => "sleep_button_battery",
            ("sleep" | "hibernate", false) => "sleep_button",
            _ => "",
        };
        let mut action = if key.is_empty() {
            "nothing".to_string()
        } else {
            eff.get(key)
                .and_then(Value::as_str)
                .unwrap_or("nothing")
                .to_string()
        };

        let (ok, detail) = if bus.map(logind_xfpm_active).unwrap_or(false) {
            action = "xfpm".into();
            (true, "left to xfce4-power-manager (it still runs)".into())
        } else {
            self.perform_action(&action, table, bus)
        };

        self.presses.push(json!({
            "time": format_local_hms(),
            "key": which,
            "which": which,
            "device": source,
            "source": source,
            "action": action,
            "ok": ok,
            "detail": detail,
        }));
        if self.presses.len() > 10 {
            let drain = self.presses.len() - 10;
            self.presses.drain(0..drain);
        }
    }

    fn handle_lid(&mut self, closed: bool, table: &KeyTable, bus: Option<&Connection>) {
        let on_bat = self.upower.effective_on_battery();
        let (done, (ok, detail)) = if closed {
            if bus.map(logind_xfpm_active).unwrap_or(false) {
                (
                    "xfpm".to_string(),
                    (true, "left to xfce4-power-manager (it still runs)".to_string()),
                )
            } else {
                let eff = self.effective_settings(table);
                let key = if on_bat { "lid_battery" } else { "lid" };
                let mut act = eff
                    .get(key)
                    .and_then(Value::as_str)
                    .unwrap_or("nothing")
                    .to_string();
                let docked = bus.map(|b| logind_prop_bool(b, "Docked")).unwrap_or(false);
                if docked {
                    let rule = bus
                        .and_then(|b| logind_prop_str(b, "HandleLidSwitchDocked"))
                        .unwrap_or_else(|| "ignore".into());
                    act = map_docked_lid_rule(&rule).to_string();
                }
                let res = if act == "display_off" {
                    let r = if in_hidden_test() {
                        (true, "display_off".into())
                    } else {
                        run_quiet("xset", &["dpms", "force", "off"])
                    };
                    self.lid_display_off = r.0;
                    r
                } else {
                    self.perform_action(&act, table, bus)
                };
                let label = if docked {
                    format!("{act} (docked)")
                } else {
                    act
                };
                (label, res)
            }
        } else {
            let res = if self.lid_display_off {
                if in_hidden_test() {
                    (true, "display_on".into())
                } else {
                    run_quiet("xset", &["dpms", "force", "on"])
                }
            } else {
                (true, "nothing".into())
            };
            let label = if self.lid_display_off {
                "display_on".to_string()
            } else {
                "nothing".to_string()
            };
            self.lid_display_off = false;
            (label, res)
        };

        self.lid_events.push(json!({
            "time": format_local_hms(),
            "lid": if closed { "closed" } else { "opened" },
            "source": if on_bat { "battery" } else { "plugged in" },
            "action": done,
            "ok": ok,
            "detail": detail,
        }));
        if self.lid_events.len() > 10 {
            let drain = self.lid_events.len() - 10;
            self.lid_events.drain(0..drain);
        }
    }

    fn ensure_keys_inhibitor(&mut self, bus: Option<&Connection>, force_reacquire: bool) {
        let Some(b) = bus else { return };
        if force_reacquire {
            self.keys_fd = None;
        }
        if self.keys_fd.is_none() {
            match take_logind_inhibit(b, KEYS_WHAT, WHY, "block") {
                Ok(fd) => self.keys_fd = Some(fd),
                Err(e) => self.push_error(e),
            }
        }
    }

    fn resolve_active_plan(&self, bus: Option<&Connection>) -> String {
        if let Some(saved) = self
            .cfg_data
            .get("plan")
            .and_then(Value::as_str)
            .and_then(|s| normalize_plan(Some(s)))
        {
            if saved == "max-performance" {
                return "max-performance".to_string();
            }
        }
        if let Some(b) = bus {
            if let Some(ppd) = query_ppd_active_profile(b) {
                return ppd;
            }
        }
        self.cfg_data
            .get("plan")
            .and_then(Value::as_str)
            .and_then(|s| normalize_plan(Some(s)))
            .unwrap_or("balanced")
            .to_string()
    }

    fn apply_dpms_and_cooling(
        &mut self,
        table: &KeyTable,
        bus: Option<&Connection>,
        force: bool,
    ) {
        self.active_plan = self.resolve_active_plan(bus);
        let eff = self.effective_settings(table);
        let is_max = self.active_plan == "max-performance";
        let disp_key = if self.upower.effective_on_battery() {
            "display_off_battery"
        } else {
            "display_off"
        };
        let display_off = if self.live || is_max {
            0
        } else {
            eff.get(disp_key).and_then(Value::as_i64).unwrap_or(0)
        };
        let dpms = self.display_method_in_force(table) == "dpms" && display_off > 0;
        let dpms_secs = (display_off * 60).max(1);
        let want = if dpms {
            format!("dpms:{dpms_secs}")
        } else {
            "off".to_string()
        };
        if force || self.xset_applied.as_deref() != Some(want.as_str()) {
            if !in_hidden_test() {
                let (ok, detail) = if dpms {
                    let s = dpms_secs.to_string();
                    run_quiet("xset", &["s", "off", "+dpms", "dpms", "0", "0", &s])
                } else {
                    run_quiet("xset", &["s", "off", "-dpms", "s", "noblank"])
                };
                if ok {
                    self.xset_applied = Some(want);
                } else {
                    self.push_error(format!("xset: {detail}"));
                }
            } else {
                self.xset_applied = Some(want);
            }
        }

        let fb = eff
            .get("fan_boost")
            .and_then(Value::as_str)
            .unwrap_or("auto")
            .to_string();
        let vf = eff
            .get("vendor_fan_mode")
            .and_then(Value::as_str)
            .unwrap_or("auto")
            .to_string();
        let ckey = (self.active_plan.clone(), fb.clone(), vf.clone());
        if force || self.last_cooling_key.as_ref() != Some(&ckey) {
            self.last_cooling_key = Some(ckey);
            let fb_eff = if is_max && fb == "auto" {
                "on"
            } else {
                fb.as_str()
            };
            self.cooling_sync = sync_cooling_for_plan(&self.active_plan, None, fb_eff, &vf);
        }
        self.sync_presentation_inhibitor(table, bus);
    }

    fn handle_resume(&mut self, table: &KeyTable, bus: Option<&Connection>) {
        self.resumes += 1;
        self.last_resume = Some(format_local_hms());
        // Force re-application of DPMS + cooling profiles + presentation inhibitor on resume from sleep
        self.apply_dpms_and_cooling(table, bus, true);
    }

    fn sync_presentation_inhibitor(&mut self, table: &KeyTable, bus: Option<&Connection>) {
        let eff = self.effective_settings(table);
        let sleep_key = if self.upower.effective_on_battery() {
            "sleep_after_battery"
        } else {
            "sleep_after"
        };
        let sleep_after = eff.get(sleep_key).and_then(Value::as_i64).unwrap_or(0);
        if sleep_after == 0 || self.live {
            if self.idle_fd.is_none() {
                if let Some(b) = bus {
                    match take_logind_inhibit(b, "idle", IDLE_WHY, "block") {
                        Ok(fd) => self.idle_fd = Some(fd),
                        Err(e) => self.push_error(e),
                    }
                }
            }
        } else {
            self.idle_fd = None;
        }
    }

    fn status_map(&self, table: &KeyTable, bus: Option<&Connection>) -> Map<String, Value> {
        let mut m = Map::new();
        let held = self.keys_fd.is_some() && bus.map(logind_has_inhibitor).unwrap_or(true);
        m.insert("inhibitor_held_by_me".into(), json!(held));
        m.insert("inhibitor_held".into(), json!(held));
        m.insert(
            "power_key_handled_by".into(),
            if held { json!(APP) } else { Value::Null },
        );
        m.insert("live_session".into(), json!(self.live));
        m.insert("presentation_mode".into(), json!(self.idle_fd.is_some()));
        m.insert("key_devices".into(), Value::Object(self.key_devices.clone()));
        m.insert(
            "display_method_in_force".into(),
            json!(self.display_method_in_force(table)),
        );
        m.insert(
            "power_source".into(),
            json!(if self.upower.effective_on_battery() {
                "battery"
            } else {
                "plugged in"
            }),
        );
        m.insert("laptop".into(), json!(self.upower.is_laptop()));
        m.insert("lid_present".into(), json!(self.upower.lid_present));
        m.insert("lid_closed".into(), json!(self.upower.lid_closed));
        m.insert("battery".into(), self.upower.battery_json());
        m.insert("upower".into(), self.upower.to_json());
        m.insert("presses".into(), json!(self.presses));
        m.insert("lid_events".into(), json!(self.lid_events));
        m.insert("battery_warnings".into(), json!(self.warned));
        m.insert("active_plan".into(), json!(self.active_plan));
        m.insert("cooling_profile".into(), json!(read_platform_profile(None)));
        m.insert("cooling_sync".into(), self.cooling_sync.clone());
        m.insert("resumes".into(), json!(self.resumes));
        m.insert("last_resume".into(), json!(self.last_resume));
        m.insert("errors".into(), json!(self.errors));
        m.insert("logind_reachable".into(), json!(bus.is_some()));
        m.insert("uptime_s".into(), json!(self.started.elapsed().as_secs()));
        m
    }
}

/// Automation sessions (agent-session env / `NFUA_AUTOMATION` in the peer's environment) may never
/// put the real PC to sleep or power it off through the control socket. Inside the hidden test
/// harness every action is a stand-in, so nothing is refused there.
fn do_action_refused(action: &str, peer_pid: u32) -> bool {
    matches!(action, "sleep" | "hibernate" | "shutdown")
        && !in_hidden_test()
        && peer_is_automation(peer_pid)
}

fn handle_set_plan_timeouts(
    payload_str: &str,
    table: &KeyTable,
    cfg_path: &Path,
    shared: &Arc<Mutex<DaemonState>>,
    bus: Option<&Connection>,
) -> String {
    let Ok(payload) = serde_json::from_str::<Value>(payload_str) else {
        return "ERR invalid plan timeouts payload".into();
    };
    let Some(plan) = normalize_plan(payload.get("plan").and_then(Value::as_str)) else {
        return "ERR invalid plan timeouts payload".into();
    };
    if !PLANS.contains(&plan) {
        return "ERR invalid plan timeouts payload".into();
    }
    let Some(values) = payload.get("values").and_then(Value::as_object) else {
        return "ERR invalid plan timeouts payload".into();
    };
    let bad: Vec<&str> = values
        .keys()
        .map(String::as_str)
        .filter(|k| !TIMEOUT_KEYS.contains(k))
        .collect();
    if !bad.is_empty() {
        return format!("ERR invalid timeout key(s): {}", bad.join(", "));
    }
    let parsed = match table.parse_many(values) {
        Ok(p) => p,
        Err(e) => return format!("ERR {}", e.replace('\n', " ")),
    };
    let raw = config::read(cfg_path);
    let mut per_plan = raw
        .get("plan_timeouts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut pmap = per_plan
        .get(plan)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (k, v) in parsed {
        pmap.insert(k, v);
    }
    per_plan.insert(plan.to_string(), Value::Object(pmap.clone()));
    let mut delta = Map::new();
    delta.insert("plan_timeouts".into(), Value::Object(per_plan));
    if let Err(e) = config::merge_write(cfg_path, &delta, &[], true) {
        return format!("ERR write failed: {e}");
    }
    if let Ok(mut st) = shared.lock() {
        st.cfg_data = config::read(cfg_path);
        st.sync_presentation_inhibitor(table, bus);
    }
    format!(
        "OK {}",
        serde_json::to_string(&Value::Object(pmap)).unwrap_or_else(|_| "{}".into())
    )
}

fn run_daemon() -> i32 {
    let _lock = match InstanceLock::acquire_app(APP) {
        Ok(Some(l)) => l,
        Ok(None) => {
            eprintln!("{APP}: another handler is running");
            return 0;
        }
        Err(e) => {
            eprintln!("{APP}: lock error: {e}");
            return 1;
        }
    };

    let sig_pipe = match SignalPipe::install(false) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{APP}: signal pipe error: {e}");
            return 1;
        }
    };

    let bus = match connect_system_safe(None) {
        Ok(b) => Some(b),
        Err(e) => {
            if in_hidden_test() && env::var("DBUS_SYSTEM_BUS_ADDRESS").is_err() {
                eprintln!("{APP}: {e}");
                return 1;
            }
            eprintln!("{APP}: warning: {e}");
            None
        }
    };

    let table = key_table();
    let cfg_path = config_path();
    let mut x_watcher = XButtonWatcher::open();
    let mut state = DaemonState {
        started: Instant::now(),
        live: is_live_session(),
        cfg_data: config::read(&cfg_path),
        keys_fd: None,
        idle_fd: None,
        upower: UpowerState::default(),
        active_plan: "balanced".into(),
        lid_display_off: false,
        key_devices: x_watcher
            .as_ref()
            .map(XButtonWatcher::devices_json)
            .unwrap_or_default(),
        last_press: HashMap::new(),
        presses: Vec::new(),
        lid_events: Vec::new(),
        warned: Vec::new(),
        errors: Vec::new(),
        xset_applied: None,
        last_cooling_key: None,
        cooling_sync: Value::Null,
        resumes: 0,
        last_resume: None,
    };

    // FIRST: take logind block inhibitor for power/sleep/hibernate/lid keys
    state.ensure_keys_inhibitor(bus.as_ref(), false);
    if let Some(ref b) = bus {
        state.upower = query_upower(b);
    }
    state.apply_dpms_and_cooling(&table, bus.as_ref(), false);

    let shared = Arc::new(Mutex::new(state));

    // Background D-Bus listener: logind PrepareForSleep, PowerProfiles PropertiesChanged,
    // UPower PropertiesChanged, and NameOwnerChanged (zero polling!)
    if let Some(ref b) = bus {
        let b_clone = b.clone();
        let st_clone = Arc::clone(&shared);
        let tbl_clone = table.clone();
        // Only the signals this daemon acts on: a bare `type='signal'` rule would wake it for
        // every broadcast on the system bus (systemd units, NetworkManager, ...).
        const PROPS: &str = "org.freedesktop.DBus.Properties";
        let rules = vec![
            signal_rule(None, "org.freedesktop.login1.Manager", "PrepareForSleep", None, None),
            name_owner_rule("org.freedesktop.login1"),
            name_owner_rule(UP_DEST),
            name_owner_rule(PPD_DEST),
            name_owner_rule(PPD_LEGACY_DEST),
            signal_rule(None, PROPS, "PropertiesChanged", Some(UP_PATH), None),
            signal_rule(None, PROPS, "PropertiesChanged", Some(UP_DISPLAY), None),
            signal_rule(None, PROPS, "PropertiesChanged", Some(PPD_PATH), None),
            signal_rule(None, PROPS, "PropertiesChanged", Some(PPD_LEGACY_PATH), None),
        ];
        if let Some(signals) = spawn_signal_fanin(b, rules, "nfua-powerd") {
            thread::spawn(move || {
                for msg in signals {
                    let hdr = msg.header();
                    let iface = hdr.interface().map(|i| i.as_str()).unwrap_or("");
                    let member = hdr.member().map(|m| m.as_str()).unwrap_or("");
                    let path = hdr.path().map(|p| p.as_str()).unwrap_or("");

                    if iface == "org.freedesktop.login1.Manager" && member == "PrepareForSleep" {
                        if let Ok(going_to_sleep) = msg.body().deserialize::<bool>() {
                            if !going_to_sleep {
                                if let Ok(mut st) = st_clone.lock() {
                                    st.handle_resume(&tbl_clone, Some(&b_clone));
                                }
                            }
                        }
                        continue;
                    }

                    if iface == "org.freedesktop.DBus" && member == "NameOwnerChanged" {
                        if let Ok((name, _old, new_owner)) =
                            msg.body().deserialize::<(String, String, String)>()
                        {
                            if name == "org.freedesktop.login1" && !new_owner.is_empty() {
                                if let Ok(mut st) = st_clone.lock() {
                                    st.ensure_keys_inhibitor(Some(&b_clone), true);
                                    st.idle_fd = None;
                                    st.apply_dpms_and_cooling(&tbl_clone, Some(&b_clone), false);
                                }
                            } else if name == UP_DEST && !new_owner.is_empty() {
                                let next_up = query_upower(&b_clone);
                                if let Ok(mut st) = st_clone.lock() {
                                    st.upower = next_up;
                                    st.apply_dpms_and_cooling(&tbl_clone, Some(&b_clone), false);
                                }
                            } else if (name == PPD_DEST || name == PPD_LEGACY_DEST)
                                && !new_owner.is_empty()
                            {
                                if let Ok(mut st) = st_clone.lock() {
                                    st.apply_dpms_and_cooling(&tbl_clone, Some(&b_clone), false);
                                }
                            }
                        }
                        continue;
                    }

                    if iface != "org.freedesktop.DBus.Properties" || member != "PropertiesChanged" {
                        continue;
                    }
                    if path == PPD_PATH || path == PPD_LEGACY_PATH {
                        if let Ok(mut st) = st_clone.lock() {
                            st.apply_dpms_and_cooling(&tbl_clone, Some(&b_clone), false);
                        }
                        continue;
                    }
                    if path != UP_PATH && path != UP_DISPLAY {
                        continue;
                    }

                    let next_up = query_upower(&b_clone);
                    if let Ok(mut st) = st_clone.lock() {
                        let old_lid = st.upower.lid_closed;
                        let old_warn = st.upower.battery_warning.clone();
                        st.upower = next_up.clone();
                        if next_up.lid_present && next_up.lid_closed != old_lid {
                            st.handle_lid(next_up.lid_closed, &tbl_clone, Some(&b_clone));
                        }
                        if next_up.effective_on_battery()
                            && next_up.battery_warning != old_warn
                            && matches!(next_up.battery_warning.as_str(), "low" | "critical" | "action")
                        {
                            nfua_common_rs::i18n::reload_active_locale();
                            let pct = next_up.battery_percent.unwrap_or(0.0).round() as i64;
                            let urgent = next_up.battery_warning != "low";
                            let icon = if urgent { "battery-empty" } else { "battery-low" };
                            let text = if urgent {
                                nfua_common_rs::i18n::tr("Battery very low: {pct}% left. Plug in now or your PC will sleep or shut down soon.")
                                    .replace("{pct}", &pct.to_string())
                            } else {
                                nfua_common_rs::i18n::tr("Battery low: {pct}% left. Plug in your PC.")
                                    .replace("{pct}", &pct.to_string())
                            };
                            let label = if urgent { "critical" } else { "low" };
                            if !(label == "low" && matches!(old_warn.as_str(), "critical" | "action")) {
                                st.warned.push(label.into());
                                if st.warned.len() > 10 {
                                    let drain = st.warned.len() - 10;
                                    st.warned.drain(0..drain);
                                }
                                if !in_hidden_test() {
                                    let title = nfua_common_rs::i18n::tr("Power Options");
                                    let _ = send_notification(
                                        title,
                                        icon,
                                        title,
                                        &text,
                                        urgent,
                                        &[],
                                        Some(APP),
                                    );
                                }
                            }
                        }
                        st.sync_presentation_inhibitor(&tbl_clone, Some(&b_clone));
                    }
                }
            });
        } else if let Ok(mut st) = shared.lock() {
            st.push_error("D-Bus signal subscription failed (no resume / lid / plan events)");
        }
    }

    // Bind Unix control socket + inotify watcher on config file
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

    let mut cfg_watcher = FileWatcher::new(std::slice::from_ref(&cfg_path)).ok();

    let mut quit = false;
    while !quit && !sig_pipe.terminated() {
        let mut pfds = vec![libc::pollfd {
            fd: sig_pipe.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        let ino_idx = if let Some(ref w) = cfg_watcher {
            pfds.push(libc::pollfd {
                fd: w.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            Some(pfds.len() - 1)
        } else {
            None
        };
        let x_idx = if let Some(ref xw) = x_watcher {
            pfds.push(libc::pollfd {
                fd: xw.fd,
                events: libc::POLLIN,
                revents: 0,
            });
            Some(pfds.len() - 1)
        } else {
            None
        };
        push_server_fds(&mut pfds, &server);

        // SAFETY: Valid `pollfd` array.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
        if rc < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        if pfds[0].revents & libc::POLLIN != 0 {
            sig_pipe.drain();
            if sig_pipe.terminated() {
                break;
            }
        }

        if let Some(ii) = ino_idx {
            if pfds[ii].revents & libc::POLLIN != 0 {
                if let Some(ref mut w) = cfg_watcher {
                    if !w.drain_changes().is_empty() {
                        if let Ok(mut st) = shared.lock() {
                            st.cfg_data = config::read(&cfg_path);
                            st.apply_dpms_and_cooling(&table, bus.as_ref(), false);
                        }
                    }
                }
            }
        }

        if let Some(xi) = x_idx {
            let rev = pfds[xi].revents;
            if rev & (libc::POLLHUP | libc::POLLERR) != 0 {
                // X server vanished: keep inhibitor alive cleanly or stop if X session ended
                x_watcher = None;
                if let Ok(mut st) = shared.lock() {
                    st.key_devices.clear();
                    st.push_error("X connection lost");
                }
            } else if rev & libc::POLLIN != 0 {
                if let Some(ref mut xw) = x_watcher {
                    let evs = xw.drain_events();
                    let devs = xw.devices_json();
                    if let Ok(mut st) = shared.lock() {
                        st.key_devices = devs;
                        for (which, dev) in evs {
                            st.handle_press(which, &dev, &table, bus.as_ref());
                        }
                    }
                }
            }
        }

        server.poll_once(|line, peer_pid| {
            if line == "PING" {
                return None;
            }
            if line == "QUIT" {
                quit = true;
                return Some("OK".into());
            }
            if line == "PLAN_CHANGED" {
                if let Ok(mut st) = shared.lock() {
                    st.apply_dpms_and_cooling(&table, bus.as_ref(), false);
                }
                return Some("OK".into());
            }
            if let Some(rest) = line.strip_prefix("DO ") {
                let action = rest.trim();
                if action.is_empty() {
                    return Some("ERR usage: DO <action>".into());
                }
                if do_action_refused(action, peer_pid) {
                    return Some(format!(
                        "ERR {action} refused: the request comes from an automation session"
                    ));
                }
                let res = shared
                    .lock()
                    .map(|mut st| st.perform_action(action, &table, bus.as_ref()))
                    .unwrap_or((false, "daemon state locked".into()));
                return Some(if res.0 {
                    format!("OK {}", res.1)
                } else {
                    format!("ERR {}", res.1)
                });
            }
            if let Some(rest) = line.strip_prefix("SET_PLAN_TIMEOUTS ") {
                return Some(handle_set_plan_timeouts(
                    rest,
                    &table,
                    &cfg_path,
                    &shared,
                    bus.as_ref(),
                ));
            }
            if matches!(line, "PRESS power" | "PRESS sleep" | "PRESS hibernate") {
                if env::var("NFUA_POWER_TEST_PRESS").ok().as_deref() == Some("1") {
                    let which = line.split_whitespace().nth(1).unwrap_or("power");
                    if let Ok(mut st) = shared.lock() {
                        st.handle_press(which, "socket", &table, bus.as_ref());
                    }
                    return Some("OK".into());
                }
                return Some("ERR PRESS is for tests".into());
            }
            if let Some(reply) = cli::serve_hook(
                line,
                &table,
                || shared.lock().map(|s| s.cfg_data.clone()).unwrap_or_default(),
                |k, v| {
                    let mut delta = Map::new();
                    delta.insert(k.to_string(), v.clone());
                    config::merge_write(&cfg_path, &delta, &[], true)
                        .map_err(|e| format!("write failed: {e}"))?;
                    if let Ok(mut st) = shared.lock() {
                        st.cfg_data.insert(k.to_string(), v);
                        st.apply_dpms_and_cooling(&table, bus.as_ref(), false);
                    }
                    Ok(())
                },
                || {
                    shared
                        .lock()
                        .map(|s| s.status_map(&table, bus.as_ref()))
                        .unwrap_or_default()
                },
            ) {
                return Some(reply);
            }
            Some("ERR unknown command".into())
        });
    }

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
        None | Some("--daemon") => run_daemon(),
        Some("--help" | "-h") => {
            println!("{HELP}");
            0
        }
        Some("--quit") => {
            let _ = ipc::ask(&sock_path, "QUIT", Duration::from_secs(2));
            0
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
                    m.insert("inhibitor_held".into(), json!(false));
                    m.insert("inhibitor_held_by_me".into(), json!(false));
                    m.insert("power_key_handled_by".into(), Value::Null);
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
    fn test_plan_and_docked_lid_mapping() {
        assert_eq!(normalize_plan(Some("power-saver")), Some("power-saver"));
        assert_eq!(normalize_plan(Some("Balanced")), Some("balanced"));
        assert_eq!(normalize_plan(Some("PERFORMANCE")), Some("performance"));
        assert_eq!(normalize_plan(Some("turbo")), None);

        assert_eq!(map_docked_lid_rule("suspend"), "sleep");
        assert_eq!(map_docked_lid_rule("hybrid-sleep"), "sleep");
        assert_eq!(map_docked_lid_rule("hibernate"), "hibernate");
        assert_eq!(map_docked_lid_rule("poweroff"), "shutdown");
        assert_eq!(map_docked_lid_rule("ignore"), "nothing");
    }

    #[test]
    fn test_press_debounce_and_actions() {
        let table = key_table();
        let mut st = DaemonState {
            started: Instant::now(),
            live: false,
            cfg_data: Map::new(),
            keys_fd: None,
            idle_fd: None,
            upower: UpowerState::default(),
            active_plan: "balanced".into(),
            lid_display_off: false,
            key_devices: Map::new(),
            last_press: HashMap::new(),
            presses: Vec::new(),
            lid_events: Vec::new(),
            warned: Vec::new(),
            errors: Vec::new(),
            xset_applied: None,
            last_cooling_key: None,
            cooling_sync: Value::Null,
            resumes: 0,
            last_resume: None,
        };
        st.cfg_data.insert("button".into(), json!("nothing"));
        st.handle_press("power", "test", &table, None);
        assert_eq!(st.presses.len(), 1);
        assert_eq!(st.presses[0]["action"], "nothing");
        // Immediate second press is debounced within 1s
        st.handle_press("power", "test", &table, None);
        assert_eq!(st.presses.len(), 1);
        // Different key ("sleep") is not blocked by "power"'s debounce
        st.cfg_data.insert("sleep_button".into(), json!("nothing"));
        st.handle_press("sleep", "test", &table, None);
        assert_eq!(st.presses.len(), 2);

        // Resume increments counter & updates status_map
        st.handle_resume(&table, None);
        assert_eq!(st.resumes, 1);
        assert!(st.last_resume.is_some());
        let sm = st.status_map(&table, None);
        assert_eq!(sm["resumes"], json!(1));

        // Direct DO action dispatch
        assert_eq!(st.perform_action("nothing", &table, None), (true, "nothing".into()));
        assert!(!st.perform_action("bogus", &table, None).0);
    }

    #[test]
    fn test_cooling_sync_three_tiers() {
        let prev_allow = env::var_os("NFUA_ALLOW_AUTOMATION_WRITE");
        env::set_var("NFUA_ALLOW_AUTOMATION_WRITE", "1");

        let root = env::temp_dir().join(format!(
            "nfua-powerd-cooling-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let acpi = root.join("sys/firmware/acpi");
        let hw = root.join("sys/class/hwmon/hwmon0");
        let lg = root.join("sys/devices/platform/lg-laptop");
        fs::create_dir_all(&acpi).unwrap();
        fs::create_dir_all(&hw).unwrap();
        fs::create_dir_all(&lg).unwrap();
        fs::write(acpi.join("platform_profile_choices"), "low-power balanced performance\n").unwrap();
        fs::write(acpi.join("platform_profile"), "balanced\n").unwrap();
        fs::write(hw.join("pwm1_enable"), "2\n").unwrap();
        fs::write(lg.join("fan_mode"), "0\n").unwrap();

        let res = sync_cooling_for_plan("max-performance", Some(&root), "auto", "auto");
        assert_eq!(res["platform_profile"]["ok"], json!(true));
        assert_eq!(
            fs::read_to_string(acpi.join("platform_profile")).unwrap().trim(),
            "performance"
        );
        assert_eq!(fs::read_to_string(hw.join("pwm1_enable")).unwrap().trim(), "0");
        assert_eq!(fs::read_to_string(lg.join("fan_mode")).unwrap().trim(), "2");

        let _ = fs::remove_dir_all(&root);
        match prev_allow {
            Some(v) => env::set_var("NFUA_ALLOW_AUTOMATION_WRITE", v),
            None => env::remove_var("NFUA_ALLOW_AUTOMATION_WRITE"),
        }
    }

    #[test]
    fn test_do_action_automation_gate() {
        // Harmless actions are never gated
        assert!(!do_action_refused("nothing", 0));
        assert!(!do_action_refused("display_off", 0));
        assert!(!do_action_refused("ask", 0));
        // Power actions from an unknown peer fail closed (stand-ins inside the test harness)
        for a in ["sleep", "hibernate", "shutdown"] {
            assert_eq!(do_action_refused(a, 0), !in_hidden_test());
            assert_eq!(do_action_refused(a, 999_999_999), !in_hidden_test());
        }
    }

    #[test]
    fn test_plan_normalization_malformed() {
        assert_eq!(normalize_plan(None), None);
        assert_eq!(normalize_plan(Some("")), None);
        assert_eq!(normalize_plan(Some("  Max  ")), Some("max-performance"));
        assert_eq!(normalize_plan(Some("\u{0}")), None);
        assert_eq!(cooling_profile_for_plan("balanced", &[]), None);
        assert_eq!(
            cooling_profile_for_plan("power-saver", &["quiet".to_string()]),
            Some("quiet".to_string())
        );
        assert_eq!(plan_to_lg_fan_mode("bogus"), None);
    }
}
