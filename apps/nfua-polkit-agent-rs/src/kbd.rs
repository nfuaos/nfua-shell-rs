//! On-demand X11 XKB state watcher for live keyboard layout pill (`EN`/`UA`) and Caps Lock warning.
//!
//! Opened only while the authentication dialog is visible and closed immediately when dismissed
//! so the resident daemon uses 0% CPU and zero extra X11 connections while idle.

use std::ffi::{c_char, c_int, c_uint, c_ulong, c_void, CString};

use x11rb::protocol::xproto::{AtomEnum, ConnectionExt};
use x11rb::rust_connection::RustConnection;

const XKB_USE_CORE_KBD: c_uint = 0x100;
const LOCK_MASK: u8 = 1 << 1;
const XKB_STATE_NOTIFY: c_uint = 2;
const XKB_MODIFIER_LOCK_MASK: c_ulong = 1 << 3;
const XKB_GROUP_LOCK_MASK: c_ulong = 1 << 7;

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

struct X11XkbLib {
    handle: *mut c_void,
    open_display: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    close_display: unsafe extern "C" fn(*mut c_void) -> c_int,
    connection_number: unsafe extern "C" fn(*mut c_void) -> c_int,
    pending: unsafe extern "C" fn(*mut c_void) -> c_int,
    next_event: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
    flush: unsafe extern "C" fn(*mut c_void) -> c_int,
    xkb_get_state: unsafe extern "C" fn(*mut c_void, c_uint, *mut XkbStateRec) -> c_int,
    xkb_lock_group: unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> c_int,
    xkb_select_event_details:
        unsafe extern "C" fn(*mut c_void, c_uint, c_uint, c_ulong, c_ulong) -> c_int,
}

impl X11XkbLib {
    fn open() -> Option<Self> {
        // SAFETY: `dlopen` + `dlsym` for standard libX11 XKB symbols.
        unsafe {
            let h = libc::dlopen(c"libX11.so.6".as_ptr(), libc::RTLD_LAZY);
            if h.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let p = libc::dlsym(h, $name.as_ptr());
                    if p.is_null() {
                        libc::dlclose(h);
                        return None;
                    }
                    std::mem::transmute::<*mut c_void, $ty>(p)
                }};
            }
            Some(Self {
                handle: h,
                open_display: sym!(
                    c"XOpenDisplay",
                    unsafe extern "C" fn(*const c_char) -> *mut c_void
                ),
                close_display: sym!(c"XCloseDisplay", unsafe extern "C" fn(*mut c_void) -> c_int),
                connection_number: sym!(
                    c"XConnectionNumber",
                    unsafe extern "C" fn(*mut c_void) -> c_int
                ),
                pending: sym!(c"XPending", unsafe extern "C" fn(*mut c_void) -> c_int),
                next_event: sym!(
                    c"XNextEvent",
                    unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int
                ),
                flush: sym!(c"XFlush", unsafe extern "C" fn(*mut c_void) -> c_int),
                xkb_get_state: sym!(
                    c"XkbGetState",
                    unsafe extern "C" fn(*mut c_void, c_uint, *mut XkbStateRec) -> c_int
                ),
                xkb_lock_group: sym!(
                    c"XkbLockGroup",
                    unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> c_int
                ),
                xkb_select_event_details: sym!(
                    c"XkbSelectEventDetails",
                    unsafe extern "C" fn(*mut c_void, c_uint, c_uint, c_ulong, c_ulong) -> c_int
                ),
            })
        }
    }
}

impl Drop for X11XkbLib {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: Valid `dlopen` handle.
            unsafe {
                libc::dlclose(self.handle);
            }
        }
    }
}

pub fn short_label(code: &str) -> String {
    match code.trim().to_ascii_lowercase().as_str() {
        "us" | "gb" => "EN".into(),
        "ua" => "UA".into(),
        "de" => "DE".into(),
        "fr" => "FR".into(),
        "es" => "ES".into(),
        "pl" => "PL".into(),
        "it" => "IT".into(),
        "pt" => "PT".into(),
        "jp" => "JP".into(),
        "kr" => "KR".into(),
        "cn" => "CN".into(),
        other => {
            let s: String = other.chars().take(3).collect::<String>().to_uppercase();
            if s.is_empty() {
                "EN".into()
            } else {
                s
            }
        }
    }
}

/// Read configured XKB layout codes (e.g. `["us", "ua"]`) directly from the X11 root window
/// property `_XKB_RULES_NAMES` (0.05 ms, zero subprocesses!).
pub fn query_layouts_x11(conn: &RustConnection, root: u32) -> Vec<String> {
    if let Ok(Ok(atom_rep)) = conn
        .intern_atom(false, b"_XKB_RULES_NAMES")
        .map(|c| c.reply())
    {
        if let Ok(Ok(prop)) = conn
            .get_property(false, root, atom_rep.atom, AtomEnum::STRING, 0, 1024)
            .map(|c| c.reply())
        {
            // `_XKB_RULES_NAMES` is NUL-separated: [rules, model, layout, variant, options]
            let parts: Vec<&[u8]> = prop.value.split(|&b| b == 0).collect();
            if let Some(layout_bytes) = parts.get(2) {
                let layout_str = String::from_utf8_lossy(layout_bytes);
                let codes: Vec<String> = layout_str
                    .split(',')
                    .map(|c| c.trim().to_ascii_lowercase())
                    .filter(|c| !c.is_empty())
                    .collect();
                if !codes.is_empty() {
                    return codes;
                }
            }
        }
    }
    vec!["us".to_string()]
}

pub struct KbdWatcher {
    lib: Option<X11XkbLib>,
    dpy: *mut c_void,
    layouts: Vec<String>,
    group: usize,
    caps: bool,
    caps_override: Option<bool>,
}

impl KbdWatcher {
    pub fn open(conn: &RustConnection, root: u32) -> Self {
        let display_name = std::env::var("DISPLAY").ok();
        let layouts = query_layouts_x11(conn, root);
        let mut w = Self {
            lib: None,
            dpy: std::ptr::null_mut(),
            layouts,
            group: 0,
            caps: false,
            caps_override: None,
        };
        let Some(ref dname) = display_name else {
            return w;
        };
        let Ok(c_dname) = CString::new(dname.as_str()) else {
            return w;
        };
        let Some(lib) = X11XkbLib::open() else {
            return w;
        };
        // SAFETY: Valid C string passed to `XOpenDisplay`.
        let dpy = unsafe { (lib.open_display)(c_dname.as_ptr()) };
        if dpy.is_null() {
            return w;
        }
        let keep = XKB_GROUP_LOCK_MASK | XKB_MODIFIER_LOCK_MASK;
        // SAFETY: Valid Display pointer from `XOpenDisplay`.
        unsafe {
            (lib.xkb_select_event_details)(dpy, XKB_USE_CORE_KBD, XKB_STATE_NOTIFY, keep, keep);
            (lib.flush)(dpy);
        }
        w.lib = Some(lib);
        w.dpy = dpy;
        let _ = w.refresh();
        w
    }

    pub fn fd(&self) -> i32 {
        if let Some(ref lib) = self.lib {
            if !self.dpy.is_null() {
                // SAFETY: Valid Display pointer.
                return unsafe { (lib.connection_number)(self.dpy) };
            }
        }
        -1
    }

    /// Drain pending XKB events and refresh `(layout_label, caps_on)`. Returns `true` if changed.
    pub fn drain_and_refresh(&mut self) -> bool {
        if let Some(ref lib) = self.lib {
            if !self.dpy.is_null() {
                let mut ev = [0i64; 24];
                // SAFETY: `XEvent` is 192 bytes (`24 * 8`) on 64-bit Linux.
                unsafe {
                    while (lib.pending)(self.dpy) > 0 {
                        (lib.next_event)(self.dpy, ev.as_mut_ptr().cast::<c_void>());
                    }
                }
            }
        }
        self.refresh()
    }

    /// Query current XKB group and Caps Lock state. Returns `true` if changed.
    pub fn refresh(&mut self) -> bool {
        let (prev_g, prev_c) = (self.group, self.caps);
        if let Some(ref lib) = self.lib {
            if !self.dpy.is_null() {
                let mut st = XkbStateRec::default();
                // SAFETY: Valid Display pointer and stack `XkbStateRec`.
                unsafe {
                    (lib.xkb_get_state)(self.dpy, XKB_USE_CORE_KBD, &mut st);
                }
                self.group = st.group as usize;
                self.caps = (st.locked_mods & LOCK_MASK) != 0;
            }
        }
        self.group != prev_g || self.caps != prev_c
    }

    /// Re-read the configured layout list (after a keymap change such as a new `setxkbmap`
    /// while the dialog is open) and the current group. Returns `true` if anything changed.
    pub fn reload_layouts(&mut self, conn: &RustConnection, root: u32) -> bool {
        let fresh = query_layouts_x11(conn, root);
        let changed = fresh != self.layouts;
        self.layouts = fresh;
        self.refresh() || changed
    }

    /// The X server went away: drop the Xlib display without another call into Xlib (any request
    /// on a dead connection runs its I/O error handler, which ends the whole process). Only the
    /// socket is closed; the small Display struct and the loaded library are left as they are.
    pub fn abandon(&mut self) {
        if !self.dpy.is_null() {
            let fd = self.fd();
            if fd >= 0 {
                // SAFETY: Closing the socket of our own (now abandoned) Display once.
                unsafe {
                    libc::close(fd);
                }
            }
            self.dpy = std::ptr::null_mut();
        }
        if let Some(lib) = self.lib.take() {
            std::mem::forget(lib);
        }
    }

    pub fn set_caps_override(&mut self, on: bool) {
        self.caps_override = Some(on);
    }

    pub fn layout_label(&self) -> String {
        if self.layouts.is_empty() {
            return "EN".into();
        }
        let idx = self.group % self.layouts.len();
        short_label(&self.layouts[idx])
    }

    pub fn active_group(&self) -> usize {
        self.group
    }

    pub fn caps_on(&self) -> bool {
        self.caps_override.unwrap_or(self.caps)
    }

    pub fn can_cycle(&self) -> bool {
        self.layouts.len() > 1 && !self.dpy.is_null()
    }

    pub fn cycle_layout(&mut self) -> bool {
        if !self.can_cycle() {
            return false;
        }
        let nxt = (self.group + 1) % self.layouts.len();
        if let Some(ref lib) = self.lib {
            // SAFETY: Valid Display pointer and group index.
            unsafe {
                (lib.xkb_lock_group)(self.dpy, XKB_USE_CORE_KBD, nxt as c_uint);
                (lib.flush)(self.dpy);
            }
        }
        self.refresh();
        true
    }
}

impl Drop for KbdWatcher {
    fn drop(&mut self) {
        if let Some(ref lib) = self.lib {
            if !self.dpy.is_null() {
                // SAFETY: Closing our owned Display handle once.
                unsafe {
                    (lib.close_display)(self.dpy);
                }
                self.dpy = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_short_labels() {
        assert_eq!(short_label("us"), "EN");
        assert_eq!(short_label("gb"), "EN");
        assert_eq!(short_label("ua"), "UA");
        assert_eq!(short_label("de"), "DE");
        assert_eq!(short_label("cz"), "CZ");
        assert_eq!(short_label(""), "EN");
    }
}
