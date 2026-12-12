//! X11 window PID discovery (`_NET_CLIENT_LIST`), fullscreen state probing, and
//! clipboard owner PID detection (`CLIPBOARD` / `PRIMARY` via X-Resource extension
//! `libXRes` + `libX11` `dlopen`, mirroring `xowners.py` and `core.window_pids()`).

use std::collections::BTreeMap;
use std::env;
use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void, CString};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, MapState, Window};
use x11rb::rust_connection::RustConnection;

use crate::sys;

pub type WindowMap = BTreeMap<u32, Vec<(String, String)>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowProbeInfo {
    pub pid: u32,
    pub wm_class: String,
    pub title: String,
    pub fullscreen: bool,
    pub active: bool,
}

fn parse_wm_class(raw: &[u8]) -> String {
    let parts: Vec<String> = raw
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    parts.last().cloned().unwrap_or_default()
}

/// Inspect managed top-level X11 windows (`_NET_CLIENT_LIST`) via `x11rb` in one
/// pipelined round trip: PID, `WM_CLASS`, title, active status, and fullscreen state.
pub fn window_details() -> Vec<WindowProbeInfo> {
    if env::var("DISPLAY").map(|d| d.is_empty()).unwrap_or(true) {
        return Vec::new();
    }
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        return Vec::new();
    };
    let Some(screen) = conn.setup().roots.get(screen_num) else {
        return Vec::new();
    };
    let root = screen.root;
    let scr_w = i32::from(screen.width_in_pixels);
    let scr_h = i32::from(screen.height_in_pixels);

    let intern = |name: &[u8]| -> Option<u32> {
        conn.intern_atom(false, name)
            .ok()?
            .reply()
            .ok()
            .map(|r| r.atom)
    };
    let (
        Some(a_client_list),
        Some(a_active),
        Some(a_pid),
        Some(a_net_name),
        Some(a_wm_name),
        Some(a_wm_class),
        Some(a_wm_state),
        Some(a_fs),
        Some(a_wm_type),
        Some(a_type_desktop),
        Some(a_type_dock),
    ) = (
        intern(b"_NET_CLIENT_LIST"),
        intern(b"_NET_ACTIVE_WINDOW"),
        intern(b"_NET_WM_PID"),
        intern(b"_NET_WM_NAME"),
        intern(b"WM_NAME"),
        intern(b"WM_CLASS"),
        intern(b"_NET_WM_STATE"),
        intern(b"_NET_WM_STATE_FULLSCREEN"),
        intern(b"_NET_WM_WINDOW_TYPE"),
        intern(b"_NET_WM_WINDOW_TYPE_DESKTOP"),
        intern(b"_NET_WM_WINDOW_TYPE_DOCK"),
    )
    else {
        return Vec::new();
    };

    let active_win: Window = conn
        .get_property(false, root, a_active, AtomEnum::WINDOW, 0, 1)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().and_then(|mut it| it.next()))
        .unwrap_or(0);

    let wins: Vec<Window> = conn
        .get_property(false, root, a_client_list, AtomEnum::WINDOW, 0, 2048)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|it| it.filter(|&w| w != 0).collect()))
        .unwrap_or_default();
    if wins.is_empty() {
        return Vec::new();
    }

    let pending: Vec<_> = wins
        .into_iter()
        .filter_map(|w| {
            let c_attr = conn.get_window_attributes(w).ok()?;
            let c_geom = conn.get_geometry(w).ok()?;
            let c_pid = conn.get_property(false, w, a_pid, AtomEnum::CARDINAL, 0, 1).ok()?;
            let c_cls = conn.get_property(false, w, a_wm_class, AtomEnum::STRING, 0, 256).ok()?;
            let c_name = conn.get_property(false, w, a_net_name, AtomEnum::ANY, 0, 512).ok()?;
            let c_wname = conn.get_property(false, w, a_wm_name, AtomEnum::ANY, 0, 512).ok()?;
            let c_state = conn.get_property(false, w, a_wm_state, AtomEnum::ATOM, 0, 32).ok()?;
            let c_type = conn.get_property(false, w, a_wm_type, AtomEnum::ATOM, 0, 16).ok()?;
            Some((w, c_attr, c_geom, c_pid, c_cls, c_name, c_wname, c_state, c_type))
        })
        .collect();
    let _ = conn.flush();

    let mut out = Vec::new();
    for (w, c_attr, c_geom, c_pid, c_cls, c_name, c_wname, c_state, c_type) in pending {
        let Ok(pid_rep) = c_pid.reply() else { continue };
        let pid = pid_rep.value32().and_then(|mut it| it.next()).unwrap_or(0);
        let wm_class = c_cls
            .reply()
            .ok()
            .map(|r| parse_wm_class(&r.value))
            .unwrap_or_default();
        if pid == 0 && wm_class.is_empty() {
            continue;
        }
        let title = c_name
            .reply()
            .ok()
            .filter(|r| !r.value.is_empty())
            .or_else(|| c_wname.reply().ok())
            .map(|r| String::from_utf8_lossy(&r.value).trim_end_matches('\0').to_string())
            .unwrap_or_default();

        let viewable = c_attr
            .reply()
            .ok()
            .is_some_and(|a| a.map_state == MapState::VIEWABLE);
        let types: Vec<u32> = c_type
            .reply()
            .ok()
            .and_then(|r| r.value32().map(|it| it.collect()))
            .unwrap_or_default();
        let is_shell_surface = types.contains(&a_type_desktop) || types.contains(&a_type_dock);
        let has_fs_state = c_state
            .reply()
            .ok()
            .and_then(|r| r.value32().map(|it| it.collect::<Vec<_>>()))
            .is_some_and(|st| st.contains(&a_fs));
        let covers_screen = c_geom.reply().ok().is_some_and(|g| {
            scr_w > 0
                && scr_h > 0
                && i32::from(g.x) <= 0
                && i32::from(g.y) <= 0
                && i32::from(g.width) >= scr_w
                && i32::from(g.height) >= scr_h
        });
        let fullscreen = viewable && !is_shell_surface && (has_fs_state || covers_screen);

        out.push(WindowProbeInfo {
            pid,
            wm_class,
            title,
            fullscreen,
            active: w == active_win,
        });
    }
    out
}

/// PIDs owning managed top-level X11 windows (`_NET_CLIENT_LIST`), with `(WM_CLASS, _NET_WM_NAME)`.
pub fn window_pids() -> WindowMap {
    let mut out: WindowMap = BTreeMap::new();
    for info in window_details() {
        if info.pid > 0 {
            out.entry(info.pid)
                .or_default()
                .push((info.wm_class, info.title));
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
