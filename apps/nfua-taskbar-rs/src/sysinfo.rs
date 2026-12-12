//! Live system indicators for `nfua-taskbar-rs`:
//! - XKB keyboard layout (`_XKB_RULES_NAMES` + `dlopen("libX11.so.6")` `XkbGetState`/`XkbLockGroup`)
//! - Audio volume & mute (`pactl` with clean dry-run support)
//! - Network status directly from `/sys/class/net` & `/sys/class/rfkill` (zero subprocesses!)
//! - Clock formatting (HH:MM[:SS] + configurable date format)

use std::collections::HashMap;
use std::env;
use std::ffi::{c_char, c_int, c_uint, c_ulong, c_void, CString};
use std::fs;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nfua_common_rs::i18n;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt, Window};
use x11rb::rust_connection::RustConnection;

use crate::audio_link::AudioLink;
use crate::glyphs::NetKind;

// ---------------------------------------------------------------------------
// XKB Layout via dlopen("libX11.so.6") + _XKB_RULES_NAMES
// ---------------------------------------------------------------------------

const XKB_USE_CORE_KBD: c_uint = 0x0100;
const XKB_STATE_NOTIFY: c_uint = 2;
const XKB_GROUP_STATE_MASK: c_ulong = 1 << 4;
const XKB_GROUP_LOCK_MASK: c_ulong = 1 << 7;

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
type FnXConnectionNumber = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnXPending = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnXNextEvent = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
type FnXkbQueryExtension = unsafe extern "C" fn(
    *mut c_void,
    *mut c_int,
    *mut c_int,
    *mut c_int,
    *mut c_int,
    *mut c_int,
) -> c_int;
type FnXkbSelectEventDetails =
    unsafe extern "C" fn(*mut c_void, c_uint, c_uint, c_ulong, c_ulong) -> c_int;
type FnXkbGetState = unsafe extern "C" fn(*mut c_void, c_uint, *mut XkbStateRec) -> c_int;
type FnXkbLockGroup = unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> c_int;

pub struct XkbHandle {
    _lib: *mut c_void,
    dpy: *mut c_void,
    fd: RawFd,
    fn_close: FnXCloseDisplay,
    fn_flush: FnXFlush,
    fn_pending: Option<FnXPending>,
    fn_next_event: Option<FnXNextEvent>,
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

            // Subscribe ONLY to XKB group state/lock transitions so the taskbar wakes
            // instantaneously (<1 ms) when Ctrl+Shift or any layout switcher changes group,
            // with ZERO wakeups during normal typing or modifier presses.
            let mut fd: RawFd = -1;
            let fn_pending: Option<FnXPending> = sym("XPending").map(|p| std::mem::transmute(p));
            let fn_next_event: Option<FnXNextEvent> =
                sym("XNextEvent").map(|p| std::mem::transmute(p));
            if let (Some(cn_sym), Some(qe_sym), Some(sel_sym)) = (
                sym("XConnectionNumber"),
                sym("XkbQueryExtension"),
                sym("XkbSelectEventDetails"),
            ) {
                let fn_conn_num: FnXConnectionNumber = std::mem::transmute(cn_sym);
                let fn_query_ext: FnXkbQueryExtension = std::mem::transmute(qe_sym);
                let fn_select_details: FnXkbSelectEventDetails = std::mem::transmute(sel_sym);
                let (mut op, mut ev, mut err, mut maj, mut min) = (0, 0, 0, 1, 0);
                if fn_query_ext(dpy, &mut op, &mut ev, &mut err, &mut maj, &mut min) != 0 {
                    let mask = XKB_GROUP_STATE_MASK | XKB_GROUP_LOCK_MASK;
                    if fn_select_details(dpy, XKB_USE_CORE_KBD, XKB_STATE_NOTIFY, mask, mask) != 0 {
                        let _ = fn_flush(dpy);
                        let raw_fd = fn_conn_num(dpy);
                        if raw_fd >= 0 {
                            fd = raw_fd;
                        }
                    }
                }
            }

            Some(Self {
                _lib: lib,
                dpy,
                fd,
                fn_close,
                fn_flush,
                fn_pending,
                fn_next_event,
                fn_get_state,
                fn_lock_group,
            })
        }
    }

    /// X11 connection file descriptor subscribed to XKB group changes (for `poll(2)`).
    pub fn fd(&self) -> Option<RawFd> {
        (self.fd >= 0).then_some(self.fd)
    }

    /// Drain all queued XKB events from the Xlib display without blocking.
    /// Returns `true` if at least one event was drained.
    pub fn drain_events(&self) -> bool {
        let (Some(pending), Some(next_ev)) = (self.fn_pending, self.fn_next_event) else {
            return false;
        };
        let mut drained = false;
        // `sizeof(XEvent)` is 192 bytes (`long pad[24]`) on LP64.
        let mut ev_buf = [0u64; 24];
        unsafe {
            while pending(self.dpy) > 0 {
                next_ev(self.dpy, ev_buf.as_mut_ptr().cast());
                drained = true;
            }
        }
        drained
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
// Audio State (default output level + mute over the taskbar's sound server link)
// ---------------------------------------------------------------------------

/// The tray volume: level and mute of the default output, kept live by the link's events.
pub struct AudioState {
    pub level: u8,
    pub muted: bool,
    pub available: bool,
    /// The one connection to the sound server.
    pub link: AudioLink,
}

impl Default for AudioState {
    fn default() -> Self {
        Self {
            level: 65,
            muted: false,
            available: false,
            link: AudioLink::with_paths(None, PathBuf::new(), Vec::new()),
        }
    }
}

impl AudioState {
    /// Connected to the sound server (none in tests, dry runs and automated sessions unless a
    /// stand-in socket is given).
    pub fn connect(mic_ignore: Vec<String>) -> Self {
        let mut a = Self { link: AudioLink::start(mic_ignore), ..Default::default() };
        a.refresh();
        a
    }

    /// Take level and mute from the link; `true` when either changed.
    pub fn sync_from_link(&mut self) -> bool {
        let before = (self.level, self.muted, self.available);
        match self.link.master() {
            Some((level, muted)) if self.link.connected() => {
                self.level = level.min(150);
                self.muted = muted;
                self.available = true;
            }
            _ => self.available = false,
        }
        before != (self.level, self.muted, self.available)
    }

    /// Read the server now (a fraction of a millisecond with a live link).
    pub fn refresh(&mut self) {
        self.link.wait_refresh(Duration::from_millis(60));
        self.sync_from_link();
    }

    /// Set the output level (up to 150 with the flyout's boost). Any level above 0 also
    /// unmutes: moving the volume means the user wants to hear it.
    pub fn set_level(&mut self, level: u8) {
        let next = level.min(150);
        if self.level == next && !self.muted {
            return;
        }
        self.level = next;
        let unmute = next > 0 && self.muted;
        if unmute {
            self.muted = false;
        }
        self.link.set_master(next as u16, unmute);
    }

    pub fn step(&mut self, delta: i32) {
        let next = (self.level as i32 + delta).clamp(0, 100) as u8;
        self.set_level(next);
    }

    pub fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        self.link.set_master_mute(self.muted);
    }

    pub fn tooltip(&self) -> String {
        if self.muted {
            i18n::tr("Speakers: muted").into()
        } else {
            let prefix = i18n::tr("Speakers: muted")
                .split(':')
                .next()
                .unwrap_or("Speakers")
                .trim();
            format!("{prefix}: {}%", self.level)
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
            label: i18n::tr("Ethernet: Connected").into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UsbNetKind {
    IPhone,
    UsbTether,
}

fn classify_usb_tether(iface_path: &Path) -> Option<UsbNetKind> {
    let dev_dir = iface_path.join("device");
    let driver_link = fs::read_link(dev_dir.join("driver")).ok()?;
    let driver = driver_link.file_name()?.to_string_lossy();
    match driver.as_ref() {
        "ipheth" => Some(UsbNetKind::IPhone),
        "rndis_host" => Some(UsbNetKind::UsbTether),
        "cdc_ether" | "cdc_ncm" | "cdc_mbim" | "qmi_wwan" => {
            let read_attr = |attr: &str| -> String {
                fs::read_to_string(dev_dir.join("..").join(attr))
                    .or_else(|_| fs::read_to_string(dev_dir.join(attr)))
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
            };
            let combined = format!("{} {}", read_attr("manufacturer"), read_attr("product"));
            if combined.contains("iphone") || combined.contains("ipad") || combined.contains("apple") {
                return Some(UsbNetKind::IPhone);
            }
            let is_usb = driver_link.to_string_lossy().contains("usb")
                || fs::canonicalize(&dev_dir)
                    .ok()
                    .is_some_and(|p| p.to_string_lossy().contains("/usb"))
                || fs::read_link(&dev_dir)
                    .ok()
                    .is_some_and(|p| p.to_string_lossy().contains("usb"))
                || dev_dir.join("../idVendor").exists()
                || dev_dir.join("idVendor").exists();
            let looks_phone = [
                "android",
                "pixel",
                "galaxy",
                "phone",
                "samsung",
                "google",
                "xiaomi",
                "oneplus",
                "tether",
                "hotspot",
                "mobile",
                "modem",
                "wwan",
                "cellular",
            ]
            .iter()
            .any(|k| combined.contains(k));
            let looks_lan_dock = [
                "ethernet",
                "gigabit",
                "10/100",
                "2.5g",
                "lan",
                "dock",
                "hub",
                "realtek",
                "asix",
                "belkin",
                "tp-link",
                "ugreen",
                "anker",
                "ax88",
            ]
            .iter()
            .any(|k| combined.contains(k));
            let always_cellular = matches!(driver.as_ref(), "cdc_mbim" | "qmi_wwan");
            if always_cellular || looks_phone || (is_usb && !looks_lan_dock) {
                Some(UsbNetKind::UsbTether)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn tr_usb_net_label(en: &'static str, uk: &'static str) -> String {
    if i18n::active_locale() == "uk" {
        uk.to_string()
    } else {
        en.to_string()
    }
}

impl NetworkState {
    pub fn refresh(&mut self) {
        if let Ok(ov) = env::var("NFUA_TASKBAR_NET_STATE") {
            match ov.as_str() {
                "wired" => {
                    self.kind = NetKind::Wired;
                    self.label = i18n::tr("Ethernet: Connected").into();
                    return;
                }
                "wifi" => {
                    self.kind = NetKind::Wifi(4);
                    self.label = i18n::tr("Wi-Fi: Connected").into();
                    return;
                }
                "disconnected" => {
                    self.kind = NetKind::Disconnected;
                    self.label = i18n::tr("Not connected").into();
                    return;
                }
                "airplane" => {
                    self.kind = NetKind::Airplane;
                    self.label = i18n::tr("Airplane mode").into();
                    return;
                }
                _ => {}
            }
        }

        let sys_root = env::var("NFUA_TASKBAR_SYSFS").unwrap_or_else(|_| "/sys".into());
        self.refresh_from_sysfs(Path::new(&sys_root));
    }

    pub(crate) fn refresh_from_sysfs(&mut self, sys_root: &Path) {
        let net_dir = sys_root.join("class/net");
        let mut iphone_usb_up = false;
        let mut usb_tether_up = false;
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
                        match classify_usb_tether(&ent.path()) {
                            Some(UsbNetKind::IPhone) => iphone_usb_up = true,
                            Some(UsbNetKind::UsbTether) => usb_tether_up = true,
                            None => wired_up = true,
                        }
                    }
                }
            }
        }

        if iphone_usb_up {
            self.kind = NetKind::Wired;
            self.label = tr_usb_net_label("iPhone USB: Connected", "iPhone USB: Підключено");
        } else if usb_tether_up {
            self.kind = NetKind::Wired;
            self.label = tr_usb_net_label("USB Tethering: Connected", "USB-модем: Підключено");
        } else if wired_up {
            self.kind = NetKind::Wired;
            self.label = i18n::tr("Ethernet: Connected").into();
        } else if wifi_up {
            self.kind = NetKind::Wifi(4);
            self.label = i18n::tr("Wi-Fi: Connected").into();
        } else {
            // Check rfkill for airplane mode (both software and hardware kill switches)
            let rf_dir = sys_root.join("class/rfkill");
            let mut radios = 0usize;
            let mut blocked = 0usize;
            if let Ok(rd) = fs::read_dir(&rf_dir) {
                for ent in rd.flatten() {
                    radios += 1;
                    let soft = fs::read_to_string(ent.path().join("soft"))
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    let hard = fs::read_to_string(ent.path().join("hard"))
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    if soft == "1" || hard == "1" {
                        blocked += 1;
                    }
                }
            }
            if radios > 0 && blocked == radios {
                self.kind = NetKind::Airplane;
                self.label = i18n::tr("Airplane mode").into();
            } else {
                self.kind = NetKind::Disconnected;
                self.label = i18n::tr("Not connected").into();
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
    let wd = i18n::tr(
        WD_SHORT
            .get(tm.tm_wday.clamp(0, 6) as usize)
            .copied()
            .unwrap_or("Mon"),
    );
    let mn = i18n::tr(
        MON_SHORT
            .get(tm.tm_mon.clamp(0, 11) as usize)
            .copied()
            .unwrap_or("Jan"),
    );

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn test_usb_tethering_and_ethernet_tooltip_labels() {
        let base = std::env::temp_dir().join(format!(
            "nfua-taskbar-usb-net-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);

        // 1. iPhone USB (ipheth)
        let sys_ip = base.join("iphone");
        let ip_if = sys_ip.join("class/net/enp0s20f0u1c4i2");
        let ip_dev = sys_ip.join("devices/usb1/1-1/1-1:4.2");
        fs::create_dir_all(&ip_if).unwrap();
        fs::create_dir_all(&ip_dev).unwrap();
        fs::write(ip_if.join("operstate"), "up\n").unwrap();
        symlink("../../../../bus/usb/drivers/ipheth", ip_dev.join("driver")).unwrap();
        symlink(&ip_dev, ip_if.join("device")).unwrap();

        // 2. Android USB (rndis_host)
        let sys_and = base.join("android");
        let and_if = sys_and.join("class/net/usb0");
        let and_dev = sys_and.join("devices/usb1/1-2/1-2:1.0");
        fs::create_dir_all(&and_if).unwrap();
        fs::create_dir_all(&and_dev).unwrap();
        fs::write(and_if.join("operstate"), "up\n").unwrap();
        symlink("../../../../bus/usb/drivers/rndis_host", and_dev.join("driver")).unwrap();
        symlink(&and_dev, and_if.join("device")).unwrap();

        // 3. Normal PCI Ethernet (r8169)
        let sys_eth = base.join("pci_eth");
        let eth_if = sys_eth.join("class/net/enp4s0");
        let eth_dev = sys_eth.join("devices/pci0/0000:04:00.0");
        fs::create_dir_all(&eth_if).unwrap();
        fs::create_dir_all(&eth_dev).unwrap();
        fs::write(eth_if.join("operstate"), "up\n").unwrap();
        symlink("../../../bus/pci/drivers/r8169", eth_dev.join("driver")).unwrap();
        symlink(&eth_dev, eth_if.join("device")).unwrap();

        {
            let _g = crate::tests::LocaleTestGuard::acquire("en");
            let mut st = NetworkState::default();
            st.refresh_from_sysfs(&sys_ip);
            assert_eq!(st.label, "iPhone USB: Connected");
            assert!(matches!(st.kind, NetKind::Wired));

            st.refresh_from_sysfs(&sys_and);
            assert_eq!(st.label, "USB Tethering: Connected");
            assert!(matches!(st.kind, NetKind::Wired));

            st.refresh_from_sysfs(&sys_eth);
            assert_eq!(st.label, "Ethernet: Connected");
            assert!(matches!(st.kind, NetKind::Wired));
        }

        {
            let _g = crate::tests::LocaleTestGuard::acquire("uk");
            let mut st = NetworkState::default();
            st.refresh_from_sysfs(&sys_ip);
            assert_eq!(st.label, "iPhone USB: Підключено");

            st.refresh_from_sysfs(&sys_and);
            assert_eq!(st.label, "USB-модем: Підключено");

            st.refresh_from_sysfs(&sys_eth);
            assert_eq!(st.label, i18n::tr("Ethernet: Connected"));
        }

        // Airplane mode detection via both software (soft=1) and hardware (hard=1) rfkill
        let sys_air_soft = base.join("air_soft");
        fs::create_dir_all(sys_air_soft.join("class/net")).unwrap();
        fs::create_dir_all(sys_air_soft.join("class/rfkill/rfkill0")).unwrap();
        fs::write(sys_air_soft.join("class/rfkill/rfkill0/soft"), "1\n").unwrap();
        fs::write(sys_air_soft.join("class/rfkill/rfkill0/hard"), "0\n").unwrap();

        let sys_air_hard = base.join("air_hard");
        fs::create_dir_all(sys_air_hard.join("class/net")).unwrap();
        fs::create_dir_all(sys_air_hard.join("class/rfkill/rfkill0")).unwrap();
        fs::write(sys_air_hard.join("class/rfkill/rfkill0/soft"), "0\n").unwrap();
        fs::write(sys_air_hard.join("class/rfkill/rfkill0/hard"), "1\n").unwrap();

        let mut st = NetworkState::default();
        st.refresh_from_sysfs(&sys_air_soft);
        assert_eq!(st.kind, NetKind::Airplane);
        st.refresh_from_sysfs(&sys_air_hard);
        assert_eq!(st.kind, NetKind::Airplane);

        let _ = fs::remove_dir_all(&base);
    }
}
