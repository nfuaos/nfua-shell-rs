//! X11, XInput2, XKB, XScreenSaver, RAII grab probe, signal pipe, and Linux process utilities.
//!
//! Safety guarantees:
//! - `XGrabProbe` uses `nfua_common_rs::x11::{KeyboardGrabGuard, PointerGrabGuard}` so any
//!   probe grab that succeeds is released immediately in `Drop` (compile-time leak-proof).
//! - All `dlopen` handles (`libX11.so.6`, `libXss.so.1`) are closed cleanly in `Drop`.

use nfua_common_rs::x11::{self, KeyboardGrabGuard, PointerGrabGuard, Rect};
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::io::RawFd;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use x11rb::connection::Connection;
use x11rb::protocol::xinput::{self, ConnectionExt as XInputExt, EventMask as XiEventMask, XIEventMask};
use x11rb::protocol::xproto::{ConnectionExt, EventMask, Window};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

// ---------------------------------------------------------------------------
// Self-pipe POSIX signal dispatcher (SIGTERM / SIGINT / SIGUSR1 / SIGUSR2)
// ---------------------------------------------------------------------------

static SIG_PIPE_W: AtomicI32 = AtomicI32::new(-1);
static SIG_TERM: AtomicBool = AtomicBool::new(false);
static SIG_USR1: AtomicBool = AtomicBool::new(false);
static SIG_USR2: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_posix_signal(sig: libc::c_int) {
    match sig {
        libc::SIGUSR1 => SIG_USR1.store(true, Ordering::SeqCst),
        libc::SIGUSR2 => SIG_USR2.store(true, Ordering::SeqCst),
        _ => SIG_TERM.store(true, Ordering::SeqCst),
    }
    let fd = SIG_PIPE_W.load(Ordering::Relaxed);
    if fd >= 0 {
        let b = [1u8];
        unsafe {
            let _ = libc::write(fd, b.as_ptr().cast(), 1);
        }
    }
}

pub struct SignalPipe {
    read_fd: RawFd,
    write_fd: RawFd,
}

impl SignalPipe {
    pub fn install(handle_usr1: bool, handle_usr2: bool) -> io::Result<Self> {
        let mut fds = [-1i32; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        SIG_TERM.store(false, Ordering::SeqCst);
        SIG_USR1.store(false, Ordering::SeqCst);
        SIG_USR2.store(false, Ordering::SeqCst);
        SIG_PIPE_W.store(fds[1], Ordering::SeqCst);

        unsafe {
            let h = handle_posix_signal as *const () as usize as libc::sighandler_t;
            libc::signal(libc::SIGTERM, h);
            libc::signal(libc::SIGINT, h);
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
            if handle_usr1 {
                libc::signal(libc::SIGUSR1, h);
            }
            if handle_usr2 {
                libc::signal(libc::SIGUSR2, h);
            }
        }
        Ok(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.read_fd
    }

    pub fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(self.read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }

    pub fn terminated(&self) -> bool {
        SIG_TERM.load(Ordering::SeqCst)
    }

    pub fn take_usr1(&self) -> bool {
        SIG_USR1.swap(false, Ordering::SeqCst)
    }

    pub fn take_usr2(&self) -> bool {
        SIG_USR2.swap(false, Ordering::SeqCst)
    }
}

impl Drop for SignalPipe {
    fn drop(&mut self) {
        SIG_PIPE_W.store(-1, Ordering::SeqCst);
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

// ---------------------------------------------------------------------------
// Fail-closed RAII X11 Grab Probe (mirrors `lockscreen/xprobe.py`)
// ---------------------------------------------------------------------------

/// Verifies whether another client (such as `xsecurelock`) holds active X11 keyboard
/// and pointer grabs. Any probe grab that accidentally succeeds is IMMEDIATELY ungrabbed
/// by `KeyboardGrabGuard` / `PointerGrabGuard`'s `Drop` implementation!
pub struct XGrabProbe {
    conn: RustConnection,
    root: Window,
}

impl XGrabProbe {
    pub fn open(display: Option<&str>) -> Option<Self> {
        #[cfg(test)]
        if !crate::settings::test_fence::hidden_display(display) {
            return None;
        }
        let (conn, screen_num) = RustConnection::connect(display).ok()?;
        let root = conn.setup().roots.get(screen_num)?.root;
        Some(Self { conn, root })
    }

    /// Returns `(keyboard_held_by_other, pointer_held_by_other)`.
    pub fn held(&self) -> (bool, bool) {
        let kbd_held = match KeyboardGrabGuard::acquire(&self.conn, self.root, false) {
            Ok(Some(guard)) => {
                // Nobody held the grab -> drop immediately!
                guard.release();
                false
            }
            Ok(None) => true,
            Err(_) => false,
        };
        let ptr_held = match PointerGrabGuard::acquire(&self.conn, self.root, false, EventMask::NO_EVENT) {
            Ok(Some(guard)) => {
                guard.release();
                false
            }
            Ok(None) => true,
            Err(_) => false,
        };
        let _ = self.conn.sync();
        (kbd_held, ptr_held)
    }
}

// ---------------------------------------------------------------------------
// XScreenSaver idle probe via dlopen("libX11.so.6") + dlopen("libXss.so.1")
// ---------------------------------------------------------------------------

#[repr(C)]
struct XScreenSaverInfoRaw {
    window: libc::c_ulong,
    state: libc::c_int,
    kind: libc::c_int,
    til_or_since: libc::c_ulong,
    idle: libc::c_ulong,
    event_mask: libc::c_ulong,
}

pub struct XssIdleProbe {
    x11_handle: *mut libc::c_void,
    xss_handle: *mut libc::c_void,
    display: *mut libc::c_void,
    root: libc::c_ulong,
    info: *mut XScreenSaverInfoRaw,
    close_display: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
    xfree: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
    query_info: unsafe extern "C" fn(
        *mut libc::c_void,
        libc::c_ulong,
        *mut XScreenSaverInfoRaw,
    ) -> libc::c_int,
}

impl XssIdleProbe {
    pub fn open() -> Option<Self> {
        unsafe {
            let x11 = libc::dlopen(c"libX11.so.6".as_ptr(), libc::RTLD_LAZY);
            if x11.is_null() {
                return None;
            }
            let xss = libc::dlopen(c"libXss.so.1".as_ptr(), libc::RTLD_LAZY);
            if xss.is_null() {
                libc::dlclose(x11);
                return None;
            }
            let open_disp = libc::dlsym(x11, c"XOpenDisplay".as_ptr());
            let def_root = libc::dlsym(x11, c"XDefaultRootWindow".as_ptr());
            let close_disp = libc::dlsym(x11, c"XCloseDisplay".as_ptr());
            let xfree = libc::dlsym(x11, c"XFree".as_ptr());
            let alloc_info = libc::dlsym(xss, c"XScreenSaverAllocInfo".as_ptr());
            let query_info = libc::dlsym(xss, c"XScreenSaverQueryInfo".as_ptr());
            if open_disp.is_null()
                || def_root.is_null()
                || close_disp.is_null()
                || xfree.is_null()
                || alloc_info.is_null()
                || query_info.is_null()
            {
                libc::dlclose(xss);
                libc::dlclose(x11);
                return None;
            }
            let open_fn: unsafe extern "C" fn(*const libc::c_char) -> *mut libc::c_void =
                std::mem::transmute(open_disp);
            let root_fn: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_ulong =
                std::mem::transmute(def_root);
            let alloc_fn: unsafe extern "C" fn() -> *mut XScreenSaverInfoRaw =
                std::mem::transmute(alloc_info);
            let display = open_fn(std::ptr::null());
            if display.is_null() {
                libc::dlclose(xss);
                libc::dlclose(x11);
                return None;
            }
            let info = alloc_fn();
            if info.is_null() {
                let close_fn: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int =
                    std::mem::transmute(close_disp);
                close_fn(display);
                libc::dlclose(xss);
                libc::dlclose(x11);
                return None;
            }
            let root = root_fn(display);
            Some(Self {
                x11_handle: x11,
                xss_handle: xss,
                display,
                root,
                info,
                close_display: std::mem::transmute::<
                    *mut libc::c_void,
                    unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
                >(close_disp),
                xfree: std::mem::transmute::<
                    *mut libc::c_void,
                    unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
                >(xfree),
                query_info: std::mem::transmute::<
                    *mut libc::c_void,
                    unsafe extern "C" fn(
                        *mut libc::c_void,
                        libc::c_ulong,
                        *mut XScreenSaverInfoRaw,
                    ) -> libc::c_int,
                >(query_info),
            })
        }
    }

    pub fn idle_ms(&self) -> u64 {
        unsafe {
            if (self.query_info)(self.display, self.root, self.info) != 0 {
                (*self.info).idle
            } else {
                0
            }
        }
    }
}

impl Drop for XssIdleProbe {
    fn drop(&mut self) {
        unsafe {
            (self.xfree)(self.info.cast());
            (self.close_display)(self.display);
            libc::dlclose(self.xss_handle);
            libc::dlclose(self.x11_handle);
        }
    }
}

// ---------------------------------------------------------------------------
// XKB state & event monitor via dlopen("libX11.so.6") (zero polling!)
// ---------------------------------------------------------------------------

const XKB_USE_CORE_KBD: libc::c_uint = 0x100;
const LOCK_MASK: u8 = 1 << 1;
const XKB_STATE_NOTIFY: libc::c_uint = 2;
const XKB_MODIFIER_LOCK_MASK: libc::c_ulong = 1 << 3;
const XKB_GROUP_LOCK_MASK: libc::c_ulong = 1 << 7;

#[repr(C)]
#[derive(Default)]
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

pub struct XkbMonitor {
    handle: *mut libc::c_void,
    display: *mut libc::c_void,
    fd: RawFd,
    get_state: unsafe extern "C" fn(*mut libc::c_void, libc::c_uint, *mut XkbStateRec) -> libc::c_int,
    lock_group: unsafe extern "C" fn(*mut libc::c_void, libc::c_uint, libc::c_uint) -> libc::c_int,
    flush: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
    pending: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
    next_event: unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void) -> libc::c_int,
    close_display: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
}

impl XkbMonitor {
    pub fn open(display_name: Option<&str>) -> Option<Self> {
        unsafe {
            let h = libc::dlopen(c"libX11.so.6".as_ptr(), libc::RTLD_LAZY);
            if h.is_null() {
                return None;
            }
            macro_rules! sym {
                ($s:literal, $ty:ty) => {{
                    let p = libc::dlsym(h, $s.as_ptr());
                    if p.is_null() {
                        libc::dlclose(h);
                        return None;
                    }
                    std::mem::transmute::<*mut libc::c_void, $ty>(p)
                }};
            }
            let open_disp = sym!(
                c"XOpenDisplay",
                unsafe extern "C" fn(*const libc::c_char) -> *mut libc::c_void
            );
            let conn_num = sym!(
                c"XConnectionNumber",
                unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int
            );
            let select_details = sym!(
                c"XkbSelectEventDetails",
                unsafe extern "C" fn(
                    *mut libc::c_void,
                    libc::c_uint,
                    libc::c_uint,
                    libc::c_ulong,
                    libc::c_ulong,
                ) -> libc::c_int
            );
            let get_state = sym!(
                c"XkbGetState",
                unsafe extern "C" fn(*mut libc::c_void, libc::c_uint, *mut XkbStateRec) -> libc::c_int
            );
            let lock_group = sym!(
                c"XkbLockGroup",
                unsafe extern "C" fn(*mut libc::c_void, libc::c_uint, libc::c_uint) -> libc::c_int
            );
            let flush = sym!(
                c"XFlush",
                unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int
            );
            let pending = sym!(
                c"XPending",
                unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int
            );
            let next_event = sym!(
                c"XNextEvent",
                unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void) -> libc::c_int
            );
            let close_display = sym!(
                c"XCloseDisplay",
                unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int
            );

            let c_disp = display_name.and_then(|s| CString::new(s).ok());
            let disp = open_disp(
                c_disp
                    .as_ref()
                    .map(|c| c.as_ptr())
                    .unwrap_or(std::ptr::null()),
            );
            if disp.is_null() {
                libc::dlclose(h);
                return None;
            }
            let mask = XKB_GROUP_LOCK_MASK | XKB_MODIFIER_LOCK_MASK;
            select_details(disp, XKB_USE_CORE_KBD, XKB_STATE_NOTIFY, mask, mask);
            flush(disp);
            let fd = conn_num(disp);
            Some(Self {
                handle: h,
                display: disp,
                fd,
                get_state,
                lock_group,
                flush,
                pending,
                next_event,
                close_display,
            })
        }
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd
    }

    /// Returns `(layout_group, caps_lock_on)`.
    pub fn state(&self) -> (usize, bool) {
        let mut st = XkbStateRec::default();
        unsafe {
            (self.get_state)(self.display, XKB_USE_CORE_KBD, &mut st);
        }
        (st.group as usize, (st.locked_mods & LOCK_MASK) != 0)
    }

    pub fn lock_group(&self, group: usize) {
        unsafe {
            (self.lock_group)(self.display, XKB_USE_CORE_KBD, group as libc::c_uint);
            (self.flush)(self.display);
        }
    }

    /// Drain all queued XKB events; returns number of events drained.
    pub fn drain(&self) -> usize {
        let mut ev = [0i64; 24];
        let mut n = 0usize;
        unsafe {
            while (self.pending)(self.display) > 0 {
                (self.next_event)(self.display, ev.as_mut_ptr().cast());
                n += 1;
            }
        }
        n
    }
}

impl Drop for XkbMonitor {
    fn drop(&mut self) {
        unsafe {
            (self.close_display)(self.display);
            libc::dlclose(self.handle);
        }
    }
}

// ---------------------------------------------------------------------------
// XInput2 raw pointer event selector on root window (works under xsecurelock grab!)
// ---------------------------------------------------------------------------

/// Raw pointer events, plus raw key presses / releases when `keys` is set (used only by the
/// Ctrl+Shift layout switch; the keycodes are never stored or logged).
pub fn enable_xi2_raw(conn: &RustConnection, root: Window, keys: bool) -> bool {
    if std::env::var("NFUA_LOCKSCREEN_TEST_NO_XI2")
        .ok()
        .filter(|v| !v.is_empty() && v != "0")
        .is_some()
    {
        return false;
    }
    let Ok(cookie) = conn.xinput_xi_query_version(2, 2) else {
        return false;
    };
    let Ok(rep) = cookie.reply() else {
        return false;
    };
    if (rep.major_version, rep.minor_version) < (2, 1) {
        return false;
    }
    let mut mask = XIEventMask::RAW_MOTION
        | XIEventMask::RAW_BUTTON_PRESS
        | XIEventMask::RAW_BUTTON_RELEASE;
    if keys {
        mask = mask | XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_KEY_RELEASE;
    }
    let em = XiEventMask {
        deviceid: u16::from(xinput::Device::ALL_MASTER),
        mask: vec![mask],
    };
    if conn.xinput_xi_select_events(root, &[em]).is_err() {
        return false;
    }
    conn.flush().is_ok()
}

/// Query root-relative geometry `(x, y, w, h)` of an X11 window.
pub fn window_root_geometry(conn: &RustConnection, root: Window, win: Window) -> Option<Rect> {
    let geom = conn.get_geometry(win).ok()?.reply().ok()?;
    let tr = conn.translate_coordinates(win, root, 0, 0).ok()?.reply().ok()?;
    Some(Rect {
        x: i32::from(tr.dst_x),
        y: i32::from(tr.dst_y),
        width: i32::from(geom.width),
        height: i32::from(geom.height),
    })
}

/// True when `win_rect` holds the center of the RandR primary monitor (or full root fallback).
pub fn is_on_primary_monitor(conn: &RustConnection, screen_num: usize, win_rect: Rect) -> bool {
    let screen = &conn.setup().roots[screen_num];
    let fallback = Rect {
        x: 0,
        y: 0,
        width: i32::from(screen.width_in_pixels),
        height: i32::from(screen.height_in_pixels),
    };
    let (primary, _) = x11::primary_monitor(conn, screen.root, fallback);
    let cx = primary.x + primary.width / 2;
    let cy = primary.y + primary.height / 2;
    cx >= win_rect.x
        && cx < win_rect.x + win_rect.width
        && cy >= win_rect.y
        && cy < win_rect.y + win_rect.height
}

// ---------------------------------------------------------------------------
// Linux /proc, clock, network, VT, and suspend helpers
// ---------------------------------------------------------------------------

pub fn proc_stat_comm_ppid_state(pid: u32) -> Option<(String, u32, char)> {
    let raw = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let open = raw.find('(')?;
    let close = raw.rfind(')')?;
    if close <= open {
        return None;
    }
    let comm = raw[open + 1..close].to_string();
    let tail = raw.get(close + 2..)?;
    let mut it = tail.split_whitespace();
    let state = it.next()?.chars().next()?;
    let ppid = it.next()?.parse::<u32>().ok()?;
    Some((comm, ppid, state))
}

pub fn proc_alive(pid: u32) -> bool {
    if pid <= 1 {
        return false;
    }
    match proc_stat_comm_ppid_state(pid) {
        Some((_, _, st)) => st != 'Z' && st != 'X',
        None => false,
    }
}

pub fn proc_ancestors(mut pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    for _ in 0..64 {
        let Some((_, ppid, _)) = proc_stat_comm_ppid_state(pid) else {
            break;
        };
        if ppid <= 1 || ppid == pid {
            break;
        }
        out.push(ppid);
        pid = ppid;
    }
    out
}

pub fn proc_descends(mut pid: u32, ancestor: u32, depth: usize) -> bool {
    for _ in 0..depth {
        if pid == ancestor {
            return true;
        }
        let Some((_, ppid, _)) = proc_stat_comm_ppid_state(pid) else {
            return false;
        };
        if ppid <= 1 {
            return false;
        }
        pid = ppid;
    }
    false
}

pub fn xsecurelock_ancestor(pid: u32) -> Option<u32> {
    for a in proc_ancestors(pid) {
        if let Some((comm, _, _)) = proc_stat_comm_ppid_state(a) {
            if comm == "xsecurelock" {
                return Some(a);
            }
        }
    }
    None
}

pub fn proc_cmdline_bytes(pid: u32) -> Option<Vec<u8>> {
    fs::read(format!("/proc/{pid}/cmdline")).ok()
}

pub fn proc_argv_basename_is(pid: u32, expected: &str, max_args: usize) -> bool {
    let Some(raw) = proc_cmdline_bytes(pid) else {
        return false;
    };
    raw.split(|&b| b == 0)
        .take(max_args)
        .filter(|s| !s.is_empty())
        .any(|arg| {
            let s = String::from_utf8_lossy(arg);
            Path::new(s.as_ref())
                .file_name()
                .and_then(|n| n.to_str())
                == Some(expected)
        })
}

pub fn is_own_saver_pid(pid: u32) -> bool {
    let Ok(md) = fs::metadata(format!("/proc/{pid}")) else {
        return false;
    };
    use std::os::unix::fs::MetadataExt;
    if md.uid() != unsafe { libc::getuid() } {
        return false;
    }
    let Some(raw) = proc_cmdline_bytes(pid) else {
        return false;
    };
    let args: Vec<String> = raw
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    let has_saver_flag = args.iter().any(|a| a == "--saver");
    let has_lock_bin = args.iter().any(|a| {
        a.ends_with("lockui.py")
            || a.ends_with("nfua-lockscreen-rs")
            || a.ends_with("nfua-lockscreen")
            || a.ends_with("saver_nfua")
    });
    has_saver_flag && has_lock_bin
}

/// Seconds the system has spent suspended (`CLOCK_BOOTTIME - CLOCK_MONOTONIC`).
pub fn sleep_offset_secs() -> f64 {
    let mut bt = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let mut mt = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut bt);
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut mt);
    }
    let b = bt.tv_sec as f64 + bt.tv_nsec as f64 * 1e-9;
    let m = mt.tv_sec as f64 + mt.tv_nsec as f64 * 1e-9;
    b - m
}

/// True when any non-loopback network interface has carrier up.
pub fn network_up() -> bool {
    let Ok(entries) = fs::read_dir("/sys/class/net") else {
        return false;
    };
    for ent in entries.flatten() {
        let name = ent.file_name();
        if name == "lo" {
            continue;
        }
        let base = ent.path();
        let oper = fs::read_to_string(base.join("operstate"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let carrier = fs::read_to_string(base.join("carrier"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if matches!(oper.as_str(), "up" | "unknown") && carrier == "1" {
            return true;
        }
    }
    false
}

/// Active virtual terminal (e.g. `"tty7"`), respecting `NFUA_LOCK_TEST_ACTIVE_VT` in tests.
pub fn active_vt() -> String {
    let path = std::env::var("NFUA_LOCK_TEST_ACTIVE_VT")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/sys/class/tty/tty0/active".to_string());
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Query logind `CanSuspend` (honoring `NFUA_LOCKSCREEN_CANSUSPEND` override).
pub fn can_suspend() -> bool {
    if let Ok(v) = std::env::var("NFUA_LOCKSCREEN_CANSUSPEND") {
        if !v.is_empty() {
            return v == "yes";
        }
    }
    if let Ok(bus) = zbus::blocking::Connection::system() {
        if let Ok(rep) = bus.call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "CanSuspend",
            &(),
        ) {
            if let Ok(ans) = rep.body().deserialize::<String>() {
                return ans == "yes";
            }
        }
    }
    false
}

/// Best-effort desktop notification via `notify-send`.
pub fn notify_desktop(body: &str) {
    if crate::settings::in_hidden_test() {
        return;
    }
    let summary = nfua_common_rs::i18n::tr("Lock screen");
    let mut cmd = Command::new("notify-send");
    cmd.args([
        "-a",
        summary,
        "-i",
        "system-lock-screen",
        summary,
        body,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    let _ = nfua_common_rs::paths::spawn_reaped(&mut cmd);
}

/// Encode a logind session ID into its D-Bus object path suffix (matching `locker.py`).
pub fn logind_session_object_path(sid: &str) -> String {
    let mut out = String::from("/org/freedesktop/login1/session/");
    for (i, ch) in sid.chars().enumerate() {
        if ch.is_ascii_alphanumeric() && !(i == 0 && ch.is_ascii_digit()) {
            out.push(ch);
        } else {
            out.push_str(&format!("_{:02x}", ch as u32));
        }
    }
    out
}

/// Open a `CLOCK_REALTIME` timerfd armed for the next wall-clock minute boundary.
pub struct MinuteTimerFd {
    fd: RawFd,
}

impl MinuteTimerFd {
    pub fn new() -> Option<Self> {
        let fd = unsafe {
            libc::timerfd_create(
                libc::CLOCK_REALTIME,
                libc::TFD_NONBLOCK | libc::TFD_CLOEXEC,
            )
        };
        if fd < 0 {
            return None;
        }
        let t = Self { fd };
        t.arm();
        Some(t)
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd
    }

    pub fn arm(&self) {
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        unsafe {
            libc::clock_gettime(libc::CLOCK_REALTIME, &mut now);
        }
        let next_sec = (now.tv_sec / 60 + 1) * 60;
        let its = libc::itimerspec {
            it_interval: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: libc::timespec {
                tv_sec: next_sec,
                tv_nsec: 20_000_000, // +20 ms after minute boundary
            },
        };
        const TFD_TIMER_CANCEL_ON_SET: libc::c_int = 1 << 1;
        unsafe {
            libc::timerfd_settime(
                self.fd,
                libc::TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET,
                &its,
                std::ptr::null_mut(),
            );
        }
    }

    pub fn drain_and_rearm(&self) {
        let mut buf = [0u8; 8];
        unsafe {
            let _ = libc::read(self.fd, buf.as_mut_ptr().cast(), buf.len());
        }
        self.arm();
    }
}

impl Drop for MinuteTimerFd {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}
