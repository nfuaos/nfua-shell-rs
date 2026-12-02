//! Live system indicators for `nfua-taskbar-rs`:
//! - XKB keyboard layout (`_XKB_RULES_NAMES` + `dlopen("libX11.so.6")` `XkbGetState`/`XkbLockGroup`)
//! - Audio volume & mute (`pactl` with clean dry-run support)
//! - Network status directly from `/sys/class/net` & `/sys/class/rfkill` (zero subprocesses!)
//! - Clock formatting (HH:MM[:SS] + configurable date format)

use std::collections::HashMap;
use std::env;
use std::ffi::{c_char, c_int, c_uint, c_void, CString};
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt, Window};
use x11rb::rust_connection::RustConnection;

use crate::config::is_dryrun;
use crate::glyphs::NetKind;

// ---------------------------------------------------------------------------
// XKB Layout via dlopen("libX11.so.6") + _XKB_RULES_NAMES
// ---------------------------------------------------------------------------

const XKB_USE_CORE_KBD: c_uint = 0x0100;

#[repr(C)]
struct XkbStateRec {
    group: u8,
    locked_group: u8,
    base_group: u16,
    latched_group: u16,
    mods: u8,
    base_mods: u8,
    latched_mods: u8,
    locked_mods: u8,
    compat_state: u8,
    grab_mods: u8,
    compat_grab_mods: u8,
    lookup_mods: u8,
    compat_lookup_mods: u8,
    ptr_buttons: u16,
}

type FnXOpenDisplay = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type FnXCloseDisplay = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnXFlush = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnXkbGetState = unsafe extern "C" fn(*mut c_void, c_uint, *mut XkbStateRec) -> c_int;
type FnXkbLockGroup = unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> c_int;

pub struct XkbHandle {
    _lib: *mut c_void,
    dpy: *mut c_void,
    fn_close: FnXCloseDisplay,
    fn_flush: FnXFlush,
    fn_get_state: FnXkbGetState,
    fn_lock_group: FnXkbLockGroup,
}

impl XkbHandle {
    pub fn open() -> Option<Self> {
        unsafe {
            let cname = CString::new("libX11.so.6").ok()?;
            let lib = libc::dlopen(cname.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            if lib.is_null() {
                return None;
            }
            let sym = |name: &str| -> Option<*mut c_void> {
                let c = CString::new(name).ok()?;
                let p = libc::dlsym(lib, c.as_ptr());
                if p.is_null() { None } else { Some(p) }
            };
            let fn_open: FnXOpenDisplay = std::mem::transmute(sym("XOpenDisplay")?);
            let fn_close: FnXCloseDisplay = std::mem::transmute(sym("XCloseDisplay")?);
            let fn_flush: FnXFlush = std::mem::transmute(sym("XFlush")?);
            let fn_get_state: FnXkbGetState = std::mem::transmute(sym("XkbGetState")?);
            let fn_lock_group: FnXkbLockGroup = std::mem::transmute(sym("XkbLockGroup")?);
            let dpy = fn_open(std::ptr::null());
            if dpy.is_null() {
                libc::dlclose(lib);
                return None;
            }
            Some(Self {
                _lib: lib,
                dpy,
                fn_close,
                fn_flush,
                fn_get_state,
                fn_lock_group,
            })
        }
    }

    pub fn active_group(&self) -> usize {
        let mut st: XkbStateRec = unsafe { std::mem::zeroed() };
        let rc = unsafe { (self.fn_get_state)(self.dpy, XKB_USE_CORE_KBD, &mut st) };
        if rc == 0 {
            st.group as usize
        } else {
            0
        }
    }

    pub fn set_group(&self, group: usize) {
        unsafe {
            (self.fn_lock_group)(self.dpy, XKB_USE_CORE_KBD, group as c_uint);
            (self.fn_flush)(self.dpy);
        }
    }
}

impl Drop for XkbHandle {
    fn drop(&mut self) {
        unsafe {
            if !self.dpy.is_null() {
                (self.fn_close)(self.dpy);
                self.dpy = std::ptr::null_mut();
            }
            if !self._lib.is_null() {
                libc::dlclose(self._lib);
                self._lib = std::ptr::null_mut();
            }
        }
    }
}

pub fn read_xkb_layouts(conn: &RustConnection, root: Window, rules_atom: Atom) -> Vec<String> {
    if let Ok(cookie) = conn.get_property(false, root, rules_atom, AtomEnum::STRING, 0, 256) {
        if let Ok(reply) = cookie.reply() {
            let parts: Vec<String> = reply
                .value
                .split(|&b| b == 0)
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect();
            if let Some(layout_str) = parts.get(2) {
                let list: Vec<String> = layout_str
                    .split(',')
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect();
                if !list.is_empty() {
                    return list;
                }
            }
        }
    }
    vec!["us".into()]
}

pub fn layout_label(
    layouts: &[String],
    group: usize,
    labels: &HashMap<String, String>,
) -> String {
    if let Ok(v) = env::var("NFUA_TASKBAR_LAYOUT_LABEL") {
        if !v.is_empty() {
            return v;
        }
    }
    let code = layouts
        .get(group)
        .or_else(|| layouts.first())
        .map(String::as_str)
        .unwrap_or("us");
    labels
        .get(code)
        .cloned()
        .unwrap_or_else(|| code.to_uppercase())
}

// ---------------------------------------------------------------------------
// Audio State (pactl query + step + mute)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct AudioState {
    pub level: u8,
    pub muted: bool,
    pub available: bool,
}

impl Default for AudioState {
    fn default() -> Self {
        Self {
            level: 65,
            muted: false,
            available: false,
        }
    }
}

impl AudioState {
    pub fn refresh(&mut self) {
        if is_dryrun() {
            // In dryrun / isolated benchmark, avoid blocking on host PulseAudio/PipeWire
            if env::var("NFUA_TASKBAR_FAKE_AUDIO").is_ok() {
                return;
            }
        }
        let Ok(out) = Command::new("pactl")
            .args(["get-sink-volume", "@DEFAULT_SINK@"])
            .env("LC_ALL", "C")
            .stderr(Stdio::null())
            .output()
        else {
            self.available = false;
            return;
        };
        if !out.status.success() {
            self.available = false;
            return;
        }
        let s = String::from_utf8_lossy(&out.stdout);
        if let Some(pct_idx) = s.find('%') {
            let prefix = &s[..pct_idx];
            let digits: String = prefix
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            if let Ok(v) = digits.parse::<u16>() {
                self.level = v.min(100) as u8;
                self.available = true;
            }
        }
        if let Ok(mout) = Command::new("pactl")
            .args(["get-sink-mute", "@DEFAULT_SINK@"])
            .env("LC_ALL", "C")
            .stderr(Stdio::null())
            .output()
        {
            if mout.status.success() {
                let ms = String::from_utf8_lossy(&mout.stdout);
                self.muted = ms.contains("yes");
            }
        }
    }

    pub fn set_level(&mut self, level: u8) {
        let next = level.min(100);
        if self.level == next && !self.muted {
            return;
        }
        self.level = next;
        if next > 0 {
            self.muted = false;
        }
        if !is_dryrun() {
            let mut cmd = Command::new("pactl");
            cmd.args(["set-sink-volume", "@DEFAULT_SINK@", &format!("{next}%")])
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let _ = nfua_common_rs::paths::spawn_reaped(&mut cmd);
        }
    }

    pub fn step(&mut self, delta: i32) {
        let next = (self.level as i32 + delta).clamp(0, 100) as u8;
        self.set_level(next);
    }

    pub fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        if !is_dryrun() {
            let flag = if self.muted { "1" } else { "0" };
            let mut cmd = Command::new("pactl");
            cmd.args(["set-sink-mute", "@DEFAULT_SINK@", flag])
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let _ = nfua_common_rs::paths::spawn_reaped(&mut cmd);
        }
    }

    pub fn tooltip(&self) -> String {
        if self.muted {
            "Speakers: muted".into()
        } else {
            format!("Speakers: {}%", self.level)
        }
    }
}

// ---------------------------------------------------------------------------
// Network State (Zero-subprocess /sys/class/net + /sys/class/rfkill read)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct NetworkState {
    pub kind: NetKind,
    pub label: String,
}

impl Default for NetworkState {
    fn default() -> Self {
        Self {
            kind: NetKind::Wired,
            label: "Ethernet: Connected".into(),
        }
    }
}

impl NetworkState {
    pub fn refresh(&mut self) {
        if let Ok(ov) = env::var("NFUA_TASKBAR_NET_STATE") {
            match ov.as_str() {
                "wired" => {
                    self.kind = NetKind::Wired;
                    self.label = "Ethernet: Connected".into();
                    return;
                }
                "wifi" => {
                    self.kind = NetKind::Wifi(4);
                    self.label = "Wi-Fi: Connected".into();
                    return;
                }
                "disconnected" => {
                    self.kind = NetKind::Disconnected;
                    self.label = "Not connected".into();
                    return;
                }
                "airplane" => {
                    self.kind = NetKind::Airplane;
                    self.label = "Airplane mode".into();
                    return;
                }
                _ => {}
            }
        }

        let sys_root = env::var("NFUA_TASKBAR_SYSFS").unwrap_or_else(|_| "/sys".into());
        let net_dir = Path::new(&sys_root).join("class/net");
        let mut wired_up = false;
        let mut wifi_up = false;

        if let Ok(rd) = fs::read_dir(&net_dir) {
            for ent in rd.flatten() {
                let name = ent.file_name().to_string_lossy().into_owned();
                if name == "lo"
                    || name.starts_with("docker")
                    || name.starts_with("br-")
                    || name.starts_with("veth")
                    || name.starts_with("virbr")
                {
                    continue;
                }
                let oper = fs::read_to_string(ent.path().join("operstate"))
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if oper == "up" {
                    if ent.path().join("wireless").exists() || name.starts_with("wl") {
                        wifi_up = true;
                    } else {
                        wired_up = true;
                    }
                }
            }
        }

        if wired_up {
            self.kind = NetKind::Wired;
            self.label = "Ethernet: Connected".into();
        } else if wifi_up {
            self.kind = NetKind::Wifi(4);
            self.label = "Wi-Fi: Connected".into();
        } else {
            // Check rfkill for airplane mode
            let rf_dir = Path::new(&sys_root).join("class/rfkill");
            let mut radios = 0usize;
            let mut blocked = 0usize;
            if let Ok(rd) = fs::read_dir(&rf_dir) {
                for ent in rd.flatten() {
                    radios += 1;
                    let soft = fs::read_to_string(ent.path().join("soft"))
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    if soft == "1" {
                        blocked += 1;
                    }
                }
            }
            if radios > 0 && blocked == radios {
                self.kind = NetKind::Airplane;
                self.label = "Airplane mode".into();
            } else {
                self.kind = NetKind::Disconnected;
                self.label = "Not connected".into();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Clock Formatting (supports %H:%M, %H:%M:%S, %I:%M %p, %a %d %b, etc.)
// ---------------------------------------------------------------------------

const WD_SHORT: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MON_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

pub fn format_clock_tm(tm: &libc::tm, time_fmt: &str, date_fmt: &str, with_seconds: bool) -> (String, String) {
    let tf = time_fmt.trim();
    let want_sec = with_seconds || tf.contains("%S");
    let time = if tf.contains("%I") || tf.contains("%p") {
        let h24 = tm.tm_hour;
        let ampm = if h24 < 12 { "AM" } else { "PM" };
        let h12 = match h24 % 12 {
            0 => 12,
            n => n,
        };
        if want_sec {
            format!("{:02}:{:02}:{:02} {}", h12, tm.tm_min, tm.tm_sec, ampm)
        } else {
            format!("{:02}:{:02} {}", h12, tm.tm_min, ampm)
        }
    } else if want_sec {
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
    } else {
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    };

    let y = tm.tm_year + 1900;
    let m = tm.tm_mon + 1;
    let d = tm.tm_mday;
    let wd = WD_SHORT
        .get(tm.tm_wday.clamp(0, 6) as usize)
        .copied()
        .unwrap_or("Mon");
    let mn = MON_SHORT
        .get(tm.tm_mon.clamp(0, 11) as usize)
        .copied()
        .unwrap_or("Jan");

    let date = match date_fmt.trim() {
        "" => String::new(),
        "%Y-%m-%d" => format!("{y:04}-{m:02}-{d:02}"),
        "%m/%d/%Y" => format!("{m:02}/{d:02}/{y:04}"),
        "%d/%m/%Y" => format!("{d:02}/{m:02}/{y:04}"),
        "%a %d %b" => format!("{wd} {d:02} {mn}"),
        _ => format!("{d:02}.{m:02}.{y:04}"),
    };
    (time, date)
}

pub fn format_clock_now(time_fmt: &str, date_fmt: &str, with_seconds: bool) -> (String, String) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    format_clock_tm(&tm, time_fmt, date_fmt, with_seconds)
}
