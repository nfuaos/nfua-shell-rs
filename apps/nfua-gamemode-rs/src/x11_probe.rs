//! X11 window PID discovery (`_NET_CLIENT_LIST`) and clipboard owner PID detection
//! (`CLIPBOARD` / `PRIMARY` via X-Resource extension `libXRes` + `libX11` `dlopen`,
//! mirroring `xowners.py` and `core.window_pids()` with zero extra crates).

use std::collections::BTreeMap;
use std::env;
use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void, CString};
use std::process::{Command, Stdio};

use crate::sys;

pub type WindowMap = BTreeMap<u32, Vec<(String, String)>>;

/// PIDs owning managed top-level X11 windows (`_NET_CLIENT_LIST`), with `(WM_CLASS, _NET_WM_NAME)`.
pub fn window_pids() -> WindowMap {
    let mut out: WindowMap = BTreeMap::new();
    if env::var("DISPLAY").map(|d| d.is_empty()).unwrap_or(true) {
        return out;
    }
    let Ok(r) = Command::new("xprop")
        .args(["-root", "-notype", "_NET_CLIENT_LIST"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    else {
        return out;
    };
    let text = String::from_utf8_lossy(&r.stdout);
    let Some((_, rhs)) = text.split_once('#') else {
        return out;
    };
    for raw in rhs.split_whitespace() {
        let wid = raw.trim().trim_end_matches(',');
        if !wid.starts_with("0x") {
            continue;
        }
        let Ok(q) = Command::new("xprop")
            .args(["-id", wid, "-notype", "_NET_WM_PID", "_NET_WM_NAME", "WM_CLASS"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        else {
            continue;
        };
        let qtext = String::from_utf8_lossy(&q.stdout);
        let mut pid: Option<u32> = None;
        let mut title = String::new();
        let mut cls = String::new();
        for line in qtext.lines() {
            if line.starts_with("_NET_WM_PID") {
                if let Some((_, v)) = line.split_once('=') {
                    pid = v.trim().parse::<u32>().ok();
                }
            } else if line.starts_with("_NET_WM_NAME") {
                if let Some((_, v)) = line.split_once('=') {
                    title = v.trim().trim_matches('"').to_string();
                }
            } else if line.starts_with("WM_CLASS") {
                if let Some((_, v)) = line.split_once('=') {
                    let parts: Vec<&str> = v
                        .split(',')
                        .map(|s| s.trim().trim_matches('"'))
                        .filter(|s| !s.is_empty())
                        .collect();
                    if let Some(last) = parts.last() {
                        cls = (*last).to_string();
                    }
                }
            }
        }
        if let Some(p) = pid {
            out.entry(p).or_default().push((cls, title));
        }
    }
    out
}

// ------------------------------------------------------------------ XRes clipboard owners

#[repr(C)]
struct XResClientIdSpec {
    client: c_ulong,
    mask: c_uint,
}

#[repr(C)]
struct XResClientIdValue {
    spec: XResClientIdSpec,
    length: c_long,
    value: *mut c_void,
}

type FnXOpenDisplay = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type FnXCloseDisplay = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnXInternAtom = unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> c_ulong;
type FnXGetSelectionOwner = unsafe extern "C" fn(*mut c_void, c_ulong) -> c_ulong;
type FnXResQueryClientIds = unsafe extern "C" fn(
    *mut c_void,
    c_long,
    *mut XResClientIdSpec,
    *mut c_long,
    *mut *mut XResClientIdValue,
) -> c_int;
type FnXResGetClientPid = unsafe extern "C" fn(*mut XResClientIdValue) -> c_int;
type FnXResClientIdsDestroy = unsafe extern "C" fn(c_long, *mut XResClientIdValue);

/// `{pid: [selection names]}` of X11 clients owning `CLIPBOARD` / `PRIMARY`.
pub fn clipboard_owner_pids() -> BTreeMap<u32, Vec<&'static str>> {
    let mut out: BTreeMap<u32, Vec<&'static str>> = BTreeMap::new();
    let display = env::var("DISPLAY").unwrap_or_default();
    if display.is_empty() {
        return out;
    }
    let Ok(c_disp) = CString::new(display) else {
        return out;
    };

    let h_x11 = sys::dl_open("libX11.so.6");
    if h_x11.is_null() {
        return out;
    }
    let h_xres = sys::dl_open("libXRes.so.1");
    if h_xres.is_null() {
        sys::dl_close(h_x11);
        return out;
    }

    let p_open = sys::dl_sym(h_x11, "XOpenDisplay");
    let p_close = sys::dl_sym(h_x11, "XCloseDisplay");
    let p_intern = sys::dl_sym(h_x11, "XInternAtom");
    let p_owner = sys::dl_sym(h_x11, "XGetSelectionOwner");
    let p_query = sys::dl_sym(h_xres, "XResQueryClientIds");
    let p_pid = sys::dl_sym(h_xres, "XResGetClientPid");
    let p_destroy = sys::dl_sym(h_xres, "XResClientIdsDestroy");

    if p_open.is_null()
        || p_close.is_null()
        || p_intern.is_null()
        || p_owner.is_null()
        || p_query.is_null()
        || p_pid.is_null()
        || p_destroy.is_null()
    {
        sys::dl_close(h_xres);
        sys::dl_close(h_x11);
        return out;
    }

    // SAFETY: All symbols were resolved from `libX11.so.6` and `libXRes.so.1` with exact C ABI signatures.
    unsafe {
        let x_open: FnXOpenDisplay = std::mem::transmute(p_open);
        let x_close: FnXCloseDisplay = std::mem::transmute(p_close);
        let x_intern: FnXInternAtom = std::mem::transmute(p_intern);
        let x_owner: FnXGetSelectionOwner = std::mem::transmute(p_owner);
        let xres_query: FnXResQueryClientIds = std::mem::transmute(p_query);
        let xres_pid: FnXResGetClientPid = std::mem::transmute(p_pid);
        let xres_destroy: FnXResClientIdsDestroy = std::mem::transmute(p_destroy);

        let dpy = x_open(c_disp.as_ptr());
        if !dpy.is_null() {
            for sel in ["CLIPBOARD", "PRIMARY"] {
                if let Ok(c_sel) = CString::new(sel) {
                    let atom = x_intern(dpy, c_sel.as_ptr(), 0);
                    let win = x_owner(dpy, atom);
                    if win != 0 {
                        let mut spec = XResClientIdSpec {
                            client: win,
                            mask: 2, // XRES_CLIENT_ID_PID_MASK
                        };
                        let mut count: c_long = 0;
                        let mut vals: *mut XResClientIdValue = std::ptr::null_mut();
                        if xres_query(dpy, 1, &mut spec, &mut count, &mut vals) == 0
                            && !vals.is_null()
                        {
                            let mut found_pid: Option<u32> = None;
                            for i in 0..count {
                                let p = xres_pid(vals.offset(i as isize));
                                if p > 0 {
                                    found_pid = Some(p as u32);
                                }
                            }
                            xres_destroy(count, vals);
                            if let Some(pid) = found_pid {
                                out.entry(pid).or_default().push(sel);
                            }
                        }
                    }
                }
            }
            x_close(dpy);
        }
    }

    sys::dl_close(h_xres);
    sys::dl_close(h_x11);
    out
}
