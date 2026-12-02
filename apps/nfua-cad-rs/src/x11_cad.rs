//! Native X11 layer for `nfua-cad-rs` (`x11rb`):
//! - RAII `CadGrabGuard` (keyboard + pointer grabs, compile-time impossible to leak)
//! - XInput2 raw input subscription (`RawKeyPress`, `RawKeyRelease`, `RawButtonPress`,
//!   `RawButtonRelease`, `RawMotion`) on the root window (arrives during other clients' grabs)
//! - `_NET_WM_PING` sending and root `SubstructureNotify | StructureNotify` pong reception
//! - X-Resource (`XRes`) true PID attribution + `_NET_WM_PID` claim fallback
//! - Managed client enumeration, viewable override-redirect enumeration, pick-mode hit testing
//! - RandR primary monitor geometry lookup

use x11rb::connection::Connection;
use x11rb::protocol::randr;
use x11rb::protocol::res::{self, ClientIdMask, ClientIdSpec};
use x11rb::protocol::xinput::{self, EventMask as XiEventMask, XIEventMask};
use x11rb::protocol::xproto::{
    self, Allow, Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent,
    ConfigureWindowAux, ConnectionExt, EventMask, GrabMode, GrabStatus, MapState, StackMode,
    Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

pub struct Atoms {
    pub wm_protocols: Atom,
    pub net_wm_ping: Atom,
    pub net_client_list: Atom,
    pub net_client_list_stacking: Atom,
    pub net_active_window: Atom,
    pub wm_state: Atom,
    pub net_wm_pid: Atom,
    pub net_wm_name: Atom,
    pub utf8_string: Atom,
    pub wm_delete_window: Atom,
    pub net_wm_window_type: Atom,
    pub wm_transient_for: Atom,
    pub wt: [Atom; 8],
}

pub const WINDOW_TYPE_NAMES: [&str; 9] = [
    "normal",
    "dialog",
    "desktop",
    "dock",
    "splash",
    "notification",
    "utility",
    "toolbar",
    "other",
];

impl Atoms {
    pub fn intern(conn: &RustConnection) -> Result<Self, String> {
        let atom = |name: &[u8]| -> Result<Atom, String> {
            conn.intern_atom(false, name)
                .map_err(|e| format!("intern_atom: {e}"))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("intern_atom reply: {e}"))
        };
        let wt = [
            atom(b"_NET_WM_WINDOW_TYPE_NORMAL")?,
            atom(b"_NET_WM_WINDOW_TYPE_DIALOG")?,
            atom(b"_NET_WM_WINDOW_TYPE_DESKTOP")?,
            atom(b"_NET_WM_WINDOW_TYPE_DOCK")?,
            atom(b"_NET_WM_WINDOW_TYPE_SPLASH")?,
            atom(b"_NET_WM_WINDOW_TYPE_NOTIFICATION")?,
            atom(b"_NET_WM_WINDOW_TYPE_UTILITY")?,
            atom(b"_NET_WM_WINDOW_TYPE_TOOLBAR")?,
        ];
        Ok(Self {
            wm_protocols: atom(b"WM_PROTOCOLS")?,
            net_wm_ping: atom(b"_NET_WM_PING")?,
            net_client_list: atom(b"_NET_CLIENT_LIST")?,
            net_client_list_stacking: atom(b"_NET_CLIENT_LIST_STACKING")?,
            net_active_window: atom(b"_NET_ACTIVE_WINDOW")?,
            wm_state: atom(b"WM_STATE")?,
            net_wm_pid: atom(b"_NET_WM_PID")?,
            net_wm_name: atom(b"_NET_WM_NAME")?,
            utf8_string: atom(b"UTF8_STRING")?,
            wm_delete_window: atom(b"WM_DELETE_WINDOW")?,
            net_wm_window_type: atom(b"_NET_WM_WINDOW_TYPE")?,
            wm_transient_for: AtomEnum::WM_TRANSIENT_FOR.into(),
            wt,
        })
    }
}

/// Compile-time leak-proof RAII keyboard + pointer grab guard.
/// Dropping `CadGrabGuard` unconditionally ungrabs both devices and calls `AllowEvents(AsyncBoth)`.
pub struct CadGrabGuard<'a> {
    conn: &'a RustConnection,
    pub kbd: bool,
    pub ptr: bool,
    pub tries: u64,
}

impl<'a> CadGrabGuard<'a> {
    pub fn try_acquire(conn: &'a RustConnection, win: Window, cursor: u32) -> Self {
        let mut g = Self {
            conn,
            kbd: false,
            ptr: false,
            tries: 0,
        };
        g.retry(win, cursor);
        g
    }

    pub fn retry(&mut self, win: Window, cursor: u32) {
        if win == 0 || (self.kbd && self.ptr) {
            return;
        }
        self.tries = self.tries.saturating_add(1);
        if !self.kbd {
            if let Ok(ck) = self.conn.grab_keyboard(
                false,
                win,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            ) {
                if let Ok(rep) = ck.reply() {
                    self.kbd = rep.status == GrabStatus::SUCCESS;
                }
            }
        }
        if !self.ptr {
            let mask = EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::POINTER_MOTION;
            if let Ok(ck) = self.conn.grab_pointer(
                false,
                win,
                mask,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                x11rb::NONE,
                cursor,
                x11rb::CURRENT_TIME,
            ) {
                if let Ok(rep) = ck.reply() {
                    self.ptr = rep.status == GrabStatus::SUCCESS;
                }
            }
        }
        let _ = self.conn.sync();
    }

    pub fn both_held(&self) -> bool {
        self.kbd && self.ptr
    }
}

impl Drop for CadGrabGuard<'_> {
    fn drop(&mut self) {
        if self.kbd {
            let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        }
        if self.ptr {
            let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
        }
        let _ = self
            .conn
            .allow_events(Allow::ASYNC_BOTH, x11rb::CURRENT_TIME);
        let _ = self.conn.sync();
    }
}

#[derive(Debug, Clone, Copy)]
pub struct WindowInfo {
    pub state: &'static str,    // "withdrawn" | "normal" | "iconic" | "none"
    pub win_type: &'static str, // "normal" | "dialog" | "desktop" | ...
    pub viewable: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct WindowGeom {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub override_redirect: bool,
    pub viewable: bool,
}

/// Primary monitor rectangle `(x, y, w, h)` in root coordinates via RandR,
/// falling back cleanly to the full X11 screen.
pub fn primary_monitor(conn: &RustConnection, screen_num: usize) -> (i32, i32, i32, i32) {
    let Some(screen) = conn.setup().roots.get(screen_num) else {
        return (0, 0, 1920, 1080);
    };
    let root = screen.root;
    let fallback = (
        0i32,
        0i32,
        screen.width_in_pixels as i32,
        screen.height_in_pixels as i32,
    );
    let Ok(res_ck) = randr::get_screen_resources_current(conn, root) else {
        return fallback;
    };
    let Ok(res) = res_ck.reply() else {
        return fallback;
    };
    let primary_out = randr::get_output_primary(conn, root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.output)
        .unwrap_or(0);

    let mut chosen: Option<(i32, i32, i32, i32)> = None;
    for &out in &res.outputs {
        let Ok(info_ck) = randr::get_output_info(conn, out, res.config_timestamp) else {
            continue;
        };
        let Ok(info) = info_ck.reply() else {
            continue;
        };
        if info.crtc == 0 {
            continue;
        }
        let Ok(crtc_ck) = randr::get_crtc_info(conn, info.crtc, res.config_timestamp) else {
            continue;
        };
        let Ok(crtc) = crtc_ck.reply() else {
            continue;
        };
        if crtc.width == 0 || crtc.height == 0 {
            continue;
        }
        let rect = (
            crtc.x as i32,
            crtc.y as i32,
            crtc.width as i32,
            crtc.height as i32,
        );
        if out == primary_out {
            return rect;
        }
        if chosen.is_none() {
            chosen = Some(rect);
        }
    }
    chosen.unwrap_or(fallback)
}

/// Configure root window event selection:
/// - `shown == false` (idle): ONLY `PropertyChange` on root (tracks `_NET_ACTIVE_WINDOW`, 0 wakeups otherwise).
/// - `shown == true`: `PropertyChange | SubstructureNotify | StructureNotify` (sees both GTK & Qt6 `_NET_WM_PING` pongs!)
///   plus XI2 raw keys / buttons / motion for all master devices.
pub fn select_root_events(conn: &RustConnection, root: Window, xi2_ok: bool, shown: bool) {
    if xi2_ok {
        let mask = if shown {
            XIEventMask::RAW_KEY_PRESS
                | XIEventMask::RAW_KEY_RELEASE
                | XIEventMask::RAW_BUTTON_PRESS
                | XIEventMask::RAW_BUTTON_RELEASE
                | XIEventMask::RAW_MOTION
        } else {
            XIEventMask::default()
        };
        let _ = xinput::xi_select_events(
            conn,
            root,
            &[XiEventMask {
                deviceid: 1, // XIAllMasterDevices (XI2.h: XIAllDevices=0, XIAllMasterDevices=1)
                mask: vec![mask],
            }],
        );
    }
    let root_mask = if shown {
        EventMask::SUBSTRUCTURE_NOTIFY | EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE
    } else {
        EventMask::PROPERTY_CHANGE
    };
    let _ = conn.change_window_attributes(root, &ChangeWindowAttributesAux::new().event_mask(root_mask));
    let _ = conn.sync();
}

pub fn xres_pid(conn: &RustConnection, xres_ok: bool, win: Window) -> Option<u32> {
    if !xres_ok || win == 0 {
        return None;
    }
    let spec = ClientIdSpec {
        client: win,
        mask: ClientIdMask::LOCAL_CLIENT_PID,
    };
    let rep = res::query_client_ids(conn, &[spec]).ok()?.reply().ok()?;
    for item in rep.ids {
        if let Some(&pid) = item.value.first() {
            if pid > 0 {
                return Some(pid);
            }
        }
    }
    None
}

pub fn claimed_pid(conn: &RustConnection, atoms: &Atoms, win: Window) -> u32 {
    if win == 0 {
        return 0;
    }
    conn.get_property(false, win, atoms.net_wm_pid, AtomEnum::CARDINAL, 0, 1)
        .ok()
        .and_then(|c| c.reply().ok())
        .filter(|r| r.format == 32)
        .and_then(|r| r.value32().and_then(|mut it| it.next()))
        .unwrap_or(0)
}

pub fn window_pid(conn: &RustConnection, atoms: &Atoms, xres_ok: bool, win: Window) -> (u32, bool) {
    if let Some(p) = xres_pid(conn, xres_ok, win) {
        return (p, true);
    }
    let c = claimed_pid(conn, atoms, win);
    (c, false)
}

fn has_wm_state(conn: &RustConnection, atoms: &Atoms, win: Window) -> bool {
    conn.get_property(false, win, atoms.wm_state, AtomEnum::ANY, 0, 2)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|r| r.type_ != 0)
}

fn client_of_rec(conn: &RustConnection, atoms: &Atoms, win: Window, depth: u8) -> Window {
    if has_wm_state(conn, atoms, win) {
        return win;
    }
    if depth > 4 {
        return 0;
    }
    let Ok(ck) = conn.query_tree(win) else {
        return 0;
    };
    let Ok(rep) = ck.reply() else {
        return 0;
    };
    for &kid in rep.children.iter().rev() {
        let found = client_of_rec(conn, atoms, kid, depth + 1);
        if found != 0 {
            return found;
        }
    }
    0
}

pub fn client_of(conn: &RustConnection, atoms: &Atoms, win: Window) -> Window {
    let f = client_of_rec(conn, atoms, win, 0);
    if f != 0 {
        f
    } else {
        win
    }
}

fn get_window_list_prop(conn: &RustConnection, root: Window, prop: Atom) -> Option<Vec<Window>> {
    let rep = conn
        .get_property(false, root, prop, AtomEnum::WINDOW, 0, 65536)
        .ok()?
        .reply()
        .ok()?;
    if rep.format != 32 || rep.value.is_empty() {
        return None;
    }
    let wins: Vec<Window> = rep.value32()?.collect();
    Some(wins)
}

/// Managed client windows, bottom to top (`_NET_CLIENT_LIST_STACKING`, else `_NET_CLIENT_LIST`,
/// else mapped root children carrying `WM_STATE`).
pub fn clients(conn: &RustConnection, root: Window, atoms: &Atoms) -> Vec<Window> {
    if let Some(w) = get_window_list_prop(conn, root, atoms.net_client_list_stacking) {
        return w;
    }
    if let Some(w) = get_window_list_prop(conn, root, atoms.net_client_list) {
        return w;
    }
    let Ok(ck) = conn.query_tree(root) else {
        return Vec::new();
    };
    let Ok(rep) = ck.reply() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for kid in rep.children {
        let Ok(ack) = conn.get_window_attributes(kid) else {
            continue;
        };
        let Ok(attr) = ack.reply() else {
            continue;
        };
        if attr.map_state != MapState::VIEWABLE {
            continue;
        }
        let cl = client_of_rec(conn, atoms, kid, 0);
        if cl != 0 {
            out.push(cl);
        }
    }
    out
}

/// Mapped override-redirect children of `root`, bottom to top, skipping windows in `skip`.
pub fn overrides(conn: &RustConnection, root: Window, skip: &[Window]) -> Vec<Window> {
    let Ok(ck) = conn.query_tree(root) else {
        return Vec::new();
    };
    let Ok(rep) = ck.reply() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for kid in rep.children {
        if skip.contains(&kid) {
            continue;
        }
        let Ok(ack) = conn.get_window_attributes(kid) else {
            continue;
        };
        let Ok(attr) = ack.reply() else {
            continue;
        };
        if attr.map_state != MapState::VIEWABLE
            || !attr.override_redirect
            || attr.class == WindowClass::INPUT_ONLY
        {
            continue;
        }
        out.push(kid);
    }
    out
}

pub fn window_info(conn: &RustConnection, atoms: &Atoms, win: Window) -> Option<WindowInfo> {
    let attr = conn.get_window_attributes(win).ok()?.reply().ok()?;
    let viewable = attr.map_state == MapState::VIEWABLE;
    let state_val = conn
        .get_property(false, win, atoms.wm_state, atoms.wm_state, 0, 2)
        .ok()
        .and_then(|c| c.reply().ok())
        .filter(|r| r.format == 32)
        .and_then(|r| r.value32().and_then(|mut it| it.next()));
    let state = match state_val {
        Some(0) => "withdrawn",
        Some(1) => "normal",
        Some(3) => "iconic",
        None => "none",
        Some(_) => "other",
    };

    let types: Vec<u32> = conn
        .get_property(false, win, atoms.net_wm_window_type, AtomEnum::ATOM, 0, 16)
        .ok()
        .and_then(|c| c.reply().ok())
        .filter(|r| r.format == 32)
        .and_then(|r| r.value32().map(|it| it.collect()))
        .unwrap_or_default();

    let type_idx = if !types.is_empty() {
        let mut found = None;
        for &t in &types {
            if let Some(pos) = atoms.wt.iter().position(|&a| a == t) {
                found = Some(pos);
                break;
            }
        }
        found.unwrap_or(8)
    } else {
        let tr = conn
            .get_property(false, win, atoms.wm_transient_for, AtomEnum::WINDOW, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .filter(|r| r.format == 32)
            .and_then(|r| r.value32().and_then(|mut it| it.next()))
            .unwrap_or(0);
        if tr != 0 {
            1 // dialog
        } else {
            0 // normal
        }
    };

    Some(WindowInfo {
        state,
        win_type: WINDOW_TYPE_NAMES.get(type_idx).copied().unwrap_or("other"),
        viewable,
    })
}

pub fn geometry(conn: &RustConnection, root: Window, win: Window) -> Option<WindowGeom> {
    let attr = conn.get_window_attributes(win).ok()?.reply().ok()?;
    let geom = conn.get_geometry(win).ok()?.reply().ok()?;
    let tr = conn.translate_coordinates(win, root, 0, 0).ok()?.reply().ok()?;
    Some(WindowGeom {
        x: tr.dst_x as i32,
        y: tr.dst_y as i32,
        w: geom.width as i32,
        h: geom.height as i32,
        override_redirect: attr.override_redirect,
        viewable: attr.map_state == MapState::VIEWABLE,
    })
}

/// Topmost viewable window under root coordinate `(x, y)`, skipping windows in `skip`.
pub fn window_at(
    conn: &RustConnection,
    root: Window,
    atoms: &Atoms,
    x: i32,
    y: i32,
    skip: &[Window],
) -> Window {
    let Ok(ck) = conn.query_tree(root) else {
        return 0;
    };
    let Ok(rep) = ck.reply() else {
        return 0;
    };
    for &kid in rep.children.iter().rev() {
        if skip.contains(&kid) {
            continue;
        }
        let Ok(ack) = conn.get_window_attributes(kid) else {
            continue;
        };
        let Ok(attr) = ack.reply() else {
            continue;
        };
        if attr.map_state != MapState::VIEWABLE || attr.class == WindowClass::INPUT_ONLY {
            continue;
        }
        let Ok(gck) = conn.get_geometry(kid) else {
            continue;
        };
        let Ok(g) = gck.reply() else {
            continue;
        };
        let gx = g.x as i32;
        let gy = g.y as i32;
        let gw = g.width as i32 + 2 * (g.border_width as i32);
        let gh = g.height as i32 + 2 * (g.border_width as i32);
        if x < gx || y < gy || x >= gx + gw || y >= gy + gh {
            continue;
        }
        if attr.override_redirect {
            return kid;
        }
        return client_of(conn, atoms, kid);
    }
    0
}

pub fn top_window(conn: &RustConnection, root: Window) -> Window {
    let Ok(ck) = conn.query_tree(root) else {
        return 0;
    };
    let Ok(rep) = ck.reply() else {
        return 0;
    };
    for &kid in rep.children.iter().rev() {
        let Ok(ack) = conn.get_window_attributes(kid) else {
            continue;
        };
        if let Ok(attr) = ack.reply() {
            if attr.map_state == MapState::VIEWABLE && attr.class != WindowClass::INPUT_ONLY {
                return kid;
            }
        }
    }
    0
}

pub fn raise_window(conn: &RustConnection, win: Window) {
    let _ = conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
    let _ = conn.flush();
}

pub fn supports_protocol(conn: &RustConnection, atoms: &Atoms, win: Window, proto: Atom) -> bool {
    conn.get_property(false, win, atoms.wm_protocols, AtomEnum::ATOM, 0, 32)
        .ok()
        .and_then(|c| c.reply().ok())
        .filter(|r| r.format == 32)
        .and_then(|r| r.value32().map(|mut it| it.any(|a| a == proto)))
        .unwrap_or(false)
}

pub fn ping_window(conn: &RustConnection, atoms: &Atoms, win: Window, token: u32) -> bool {
    if !supports_protocol(conn, atoms, win, atoms.net_wm_ping) {
        return false;
    }
    let ev = ClientMessageEvent::new(
        32,
        win,
        atoms.wm_protocols,
        [atoms.net_wm_ping, token, win, 0, 0],
    );
    let ok = conn.send_event(false, win, EventMask::NO_EVENT, ev).is_ok();
    let _ = conn.flush();
    ok
}

pub fn close_window(conn: &RustConnection, atoms: &Atoms, win: Window) -> bool {
    if !supports_protocol(conn, atoms, win, atoms.wm_delete_window) {
        return false;
    }
    let ev = ClientMessageEvent::new(
        32,
        win,
        atoms.wm_protocols,
        [atoms.wm_delete_window, x11rb::CURRENT_TIME, 0, 0, 0],
    );
    let ok = conn.send_event(false, win, EventMask::NO_EVENT, ev).is_ok();
    let _ = conn.flush();
    ok
}

pub fn kill_client(conn: &RustConnection, win: Window) -> bool {
    if win == 0 {
        return false;
    }
    let ok = conn.kill_client(win).is_ok();
    let _ = conn.sync();
    ok
}

/// Returns `(title, instance_name, class_name)` for `win`.
pub fn window_text(conn: &RustConnection, atoms: &Atoms, win: Window) -> (String, String, String) {
    let mut title = conn
        .get_property(false, win, atoms.net_wm_name, atoms.utf8_string, 0, 1024)
        .ok()
        .and_then(|c| c.reply().ok())
        .filter(|r| r.format == 8 && !r.value.is_empty())
        .map(|r| String::from_utf8_lossy(&r.value).trim_end_matches('\0').to_string())
        .unwrap_or_default();

    if title.is_empty() {
        title = conn
            .get_property(false, win, AtomEnum::WM_NAME, AtomEnum::ANY, 0, 1024)
            .ok()
            .and_then(|c| c.reply().ok())
            .filter(|r| r.format == 8 && !r.value.is_empty())
            .map(|r| String::from_utf8_lossy(&r.value).trim_end_matches('\0').to_string())
            .unwrap_or_default();
    }

    let cls_raw = conn
        .get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
        .ok()
        .and_then(|c| c.reply().ok())
        .filter(|r| r.format == 8 && !r.value.is_empty())
        .map(|r| String::from_utf8_lossy(&r.value).into_owned())
        .unwrap_or_default();

    let mut parts = cls_raw.split('\0');
    let name = parts.next().unwrap_or("").to_string();
    let klass = parts.next().unwrap_or("").to_string();
    (title, name, klass)
}

pub fn active_window(conn: &RustConnection, root: Window, atoms: &Atoms) -> Window {
    conn.get_property(false, root, atoms.net_active_window, AtomEnum::WINDOW, 0, 1)
        .ok()
        .and_then(|c| c.reply().ok())
        .filter(|r| r.format == 32)
        .and_then(|r| r.value32().and_then(|mut it| it.next()))
        .unwrap_or(0)
}

pub fn query_pointer(conn: &RustConnection, root: Window) -> (i32, i32) {
    conn.query_pointer(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (r.root_x as i32, r.root_y as i32))
        .unwrap_or((0, 0))
}

/// Currently held physical keycodes (8..256), even during another client's grab.
pub fn keys_down(conn: &RustConnection) -> Vec<u8> {
    let Ok(ck) = conn.query_keymap() else {
        return Vec::new();
    };
    let Ok(rep) = ck.reply() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for k in 8u16..256u16 {
        let byte = rep.keys[(k >> 3) as usize];
        if ((byte >> (k & 7)) & 1) != 0 {
            out.push(k as u8);
        }
    }
    out
}

/// Set UTF-8 window title (`_NET_WM_NAME` + `WM_NAME`) on our own window.
pub fn set_window_title(conn: &RustConnection, atoms: &Atoms, win: Window, title: &str) {
    let _ = conn.change_property8(
        xproto::PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        title.as_bytes(),
    );
    let _ = conn.change_property8(
        xproto::PropMode::REPLACE,
        win,
        atoms.net_wm_name,
        atoms.utf8_string,
        title.as_bytes(),
    );
}
