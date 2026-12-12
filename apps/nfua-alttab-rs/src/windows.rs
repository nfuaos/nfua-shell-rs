//! EWMH window enumeration, MRU ordering, launcher + `_NET_WM_ICON` decoding,
//! safe XComposite / XDamage / XRender halving-step thumbnail capture, RandR monitor
//! detection, taskbar workarea resolution, and virtual desktop actions — matching
//! `nfua-alttab/{windows.py, thumbs.py, x.py, bar.py, desktops.py}` 1:1.

use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::paths;
use nfua_common_rs::x11::{self, Rect};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::composite::{self, Redirect};
use x11rb::protocol::damage::{self, Damage, ReportLevel};
use x11rb::protocol::randr;
use x11rb::protocol::render::{self, CreatePictureAux, Fixed, PictOp, Pictformat, Transform};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt, EventMask, ImageFormat,
    MapState, StackMode, SubwindowMode, Window,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

pub const ALL_DESKTOPS: u32 = 0xFFFF_FFFF;

#[derive(Debug, Clone)]
pub struct WinInfo {
    pub xid: Window,
    pub frame: Window,
    pub title: String,
    pub wm_class: String,
    pub wm_instance: String,
    pub app_hint: String,
    pub desktop: u32,
    pub minimized: bool,
    pub fullscreen: bool,
    pub bypass: bool,
    pub mapped: bool,
    pub w: i32,
    pub h: i32,
    pub geom_x: i32,
    pub geom_y: i32,
}

#[derive(Debug, Clone)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    /// BGRA32 pixels (matches X11 ZPixmap / ShmSurface natively).
    pub bgra: Vec<u8>,
}

pub struct Atoms {
    pub net_client_list: Atom,
    pub net_client_list_stacking: Atom,
    pub net_active_window: Atom,
    pub net_wm_name: Atom,
    pub net_wm_window_type: Atom,
    pub net_wm_state: Atom,
    pub net_wm_desktop: Atom,
    pub net_current_desktop: Atom,
    pub net_number_of_desktops: Atom,
    pub net_desktop_names: Atom,
    pub net_workarea: Atom,
    pub net_close_window: Atom,
    pub net_wm_icon: Atom,
    pub net_wm_bypass_compositor: Atom,
    pub net_frame_extents: Atom,
    pub net_moveresize_window: Atom,
    pub net_supporting_wm_check: Atom,
    pub net_supported: Atom,
    pub nfua_wm_snap_rect: Atom,
    pub utf8_string: Atom,
    pub kde_desktop_file: Atom,
    pub gtk_application_id: Atom,
    pub state_skip_taskbar: Atom,
    pub state_hidden: Atom,
    pub state_fullscreen: Atom,
    pub state_max_vert: Atom,
    pub state_max_horz: Atom,
    pub skip_types: HashSet<Atom>,
}

impl Atoms {
    pub fn intern(conn: &RustConnection) -> Result<Self, String> {
        let atom = |name: &[u8]| -> Result<Atom, String> {
            conn.intern_atom(false, name)
                .map_err(|e| format!("intern_atom: {e}"))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("intern_atom reply: {e}"))
        };
        let mut skip_types = HashSet::new();
        for name in [
            b"_NET_WM_WINDOW_TYPE_DESKTOP".as_slice(),
            b"_NET_WM_WINDOW_TYPE_DOCK",
            b"_NET_WM_WINDOW_TYPE_SPLASH",
            b"_NET_WM_WINDOW_TYPE_MENU",
            b"_NET_WM_WINDOW_TYPE_TOOLBAR",
        ] {
            skip_types.insert(atom(name)?);
        }
        Ok(Self {
            net_client_list: atom(b"_NET_CLIENT_LIST")?,
            net_client_list_stacking: atom(b"_NET_CLIENT_LIST_STACKING")?,
            net_active_window: atom(b"_NET_ACTIVE_WINDOW")?,
            net_wm_name: atom(b"_NET_WM_NAME")?,
            net_wm_window_type: atom(b"_NET_WM_WINDOW_TYPE")?,
            net_wm_state: atom(b"_NET_WM_STATE")?,
            net_wm_desktop: atom(b"_NET_WM_DESKTOP")?,
            net_current_desktop: atom(b"_NET_CURRENT_DESKTOP")?,
            net_number_of_desktops: atom(b"_NET_NUMBER_OF_DESKTOPS")?,
            net_desktop_names: atom(b"_NET_DESKTOP_NAMES")?,
            net_workarea: atom(b"_NET_WORKAREA")?,
            net_close_window: atom(b"_NET_CLOSE_WINDOW")?,
            net_wm_icon: atom(b"_NET_WM_ICON")?,
            net_wm_bypass_compositor: atom(b"_NET_WM_BYPASS_COMPOSITOR")?,
            net_frame_extents: atom(b"_NET_FRAME_EXTENTS")?,
            net_moveresize_window: atom(b"_NET_MOVERESIZE_WINDOW")?,
            net_supporting_wm_check: atom(b"_NET_SUPPORTING_WM_CHECK")?,
            net_supported: atom(b"_NET_SUPPORTED")?,
            nfua_wm_snap_rect: atom(b"_NFUA_WM_SNAP_RECT")?,
            utf8_string: atom(b"UTF8_STRING")?,
            kde_desktop_file: atom(b"_KDE_NET_WM_DESKTOP_FILE")?,
            gtk_application_id: atom(b"_GTK_APPLICATION_ID")?,
            state_skip_taskbar: atom(b"_NET_WM_STATE_SKIP_TASKBAR")?,
            state_hidden: atom(b"_NET_WM_STATE_HIDDEN")?,
            state_fullscreen: atom(b"_NET_WM_STATE_FULLSCREEN")?,
            state_max_vert: atom(b"_NET_WM_STATE_MAXIMIZED_VERT")?,
            state_max_horz: atom(b"_NET_WM_STATE_MAXIMIZED_HORZ")?,
            skip_types,
        })
    }
}

struct DamageWatch {
    frame: Window,
    damage: Damage,
    due: Option<Instant>,
    dirty: bool,
    first: bool,
    not_before: Instant,
}

pub struct WindowTracker {
    pub root: Window,
    pub screen_num: usize,
    pub depth: u8,
    pub atoms: Atoms,
    pub mru: Vec<Window>,
    pub active: Window,
    pub screen_w: i32,
    pub screen_h: i32,
    pub primary_rect: (i32, i32, i32, i32),
    pub monitors: Vec<(i32, i32, i32, i32)>,
    pub composite_ok: bool,
    pub damage_ok: bool,
    pub render_format: Option<Pictformat>,
    pub visual_formats: HashMap<u32, Pictformat>,
    pub redirected: HashSet<Window>,
    watches: HashMap<Window, DamageWatch>,
    by_frame: HashMap<Window, Window>,
    frame_cache: HashMap<Window, Window>,
    pub thumbs: HashMap<Window, RgbaImage>,
    pub icons: HashMap<(Window, u32), Option<RgbaImage>>,
    fallback_icons: HashMap<u32, Option<RgbaImage>>,
    pub icon_loader: IconLoader,
    pub captures_session: u64,
    pub capture_ms_session: f64,
}

fn query_pict_formats(conn: &RustConnection, screen_num: usize) -> (Option<Pictformat>, HashMap<u32, Pictformat>) {
    let mut map = HashMap::new();
    let root_visual = conn.setup().roots[screen_num].root_visual;
    let Ok(cookie) = render::query_pict_formats(conn) else {
        return (None, map);
    };
    let Ok(rep) = cookie.reply() else {
        return (None, map);
    };
    let Some(scr) = rep.screens.get(screen_num) else {
        return (None, map);
    };
    let mut root_fmt = None;
    for d in &scr.depths {
        for v in &d.visuals {
            map.insert(v.visual, v.format);
            if v.visual == root_visual {
                root_fmt = Some(v.format);
            }
        }
    }
    (root_fmt, map)
}

/// Validate a BGRX capture frame (ported 1:1 from `thumbs.py:is_valid_capture`):
/// rejects empty/invalid dims, all-zero dead Glamor frames, and >95% full-RGB snow noise.
pub fn is_valid_capture(data: &[u8], w: usize, h: usize) -> bool {
    if w == 0 || h == 0 || data.len() < w * h * 4 {
        return false;
    }
    let stride = w * 4;
    let probes = [
        (0, 0),
        (h / 2, w / 2),
        (h - 1, w - 1),
        (0, w - 1),
        (h - 1, 0),
    ];
    let mut has_rgb = false;
    for (py, px) in probes {
        let i = py * stride + px * 4;
        if data[i] != 0 || data[i + 1] != 0 || data[i + 2] != 0 {
            has_rgb = true;
            break;
        }
    }
    if !has_rgb {
        for chunk in data[..w * h * 4].as_chunks::<4>().0 {
            if chunk[0] != 0 || chunk[1] != 0 || chunk[2] != 0 {
                has_rgb = true;
                break;
            }
        }
        if !has_rgb {
            return false;
        }
    }

    let bx = usize::from(w >= 6);
    let by = usize::from(h >= 6);
    let (x0, x1) = (bx, w - bx);
    let (y0, y1) = (by, h - by);
    let sx = ((x1.saturating_sub(x0).saturating_sub(1)) / 24).max(1);
    let sy = ((y1.saturating_sub(y0).saturating_sub(1)) / 24).max(1);

    let mut pairs = 0usize;
    let mut sharp = 0usize;
    let mut nonzero = 0usize;
    let mut sampled = 0usize;

    let mut y = y0;
    while y < y1 {
        let row = y * stride;
        let has_down = y + 1 < y1;
        let mut x = x0;
        while x < x1 {
            let i = row + x * 4;
            let (b, g, r) = (data[i] as i32, data[i + 1] as i32, data[i + 2] as i32);
            sampled += 1;
            if b != 0 || g != 0 || r != 0 {
                nonzero += 1;
            }
            if x + 1 < x1 {
                pairs += 1;
                if (data[i + 4] as i32 - b).abs() > 45
                    && (data[i + 5] as i32 - g).abs() > 45
                    && (data[i + 6] as i32 - r).abs() > 45
                {
                    sharp += 1;
                }
            }
            if has_down {
                let j = i + stride;
                pairs += 1;
                if (data[j] as i32 - b).abs() > 45
                    && (data[j + 1] as i32 - g).abs() > 45
                    && (data[j + 2] as i32 - r).abs() > 45
                {
                    sharp += 1;
                }
            }
            x += sx;
        }
        y += sy;
    }

    !(pairs > 0 && nonzero >= (sampled / 10).max(2) && sharp * 20 > pairs * 19)
}

impl WindowTracker {
    pub fn new(conn: &RustConnection, screen_num: usize) -> Result<Self, String> {
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let depth = screen.root_depth;
        let atoms = Atoms::intern(conn)?;
        let composite_ok = composite::query_version(conn, 0, 4)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        let damage_ok = damage::query_version(conn, 1, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        let (render_format, visual_formats) = query_pict_formats(conn, screen_num);

        let mut tracker = Self {
            root,
            screen_num,
            depth,
            atoms,
            mru: Vec::new(),
            active: 0,
            screen_w: screen.width_in_pixels as i32,
            screen_h: screen.height_in_pixels as i32,
            primary_rect: (0, 0, screen.width_in_pixels as i32, screen.height_in_pixels as i32),
            monitors: vec![(0, 0, screen.width_in_pixels as i32, screen.height_in_pixels as i32)],
            composite_ok,
            damage_ok,
            render_format,
            visual_formats,
            redirected: HashSet::new(),
            watches: HashMap::new(),
            by_frame: HashMap::new(),
            frame_cache: HashMap::new(),
            thumbs: HashMap::new(),
            icons: HashMap::new(),
            fallback_icons: HashMap::new(),
            icon_loader: IconLoader::new(),
            captures_session: 0,
            capture_ms_session: 0.0,
        };
        tracker.refresh_monitors(conn);
        let mut stacking = tracker.client_list(conn, true);
        stacking.reverse();
        tracker.mru = stacking;
        tracker.note_active(conn);
        Ok(tracker)
    }

    pub fn refresh_monitors(&mut self, conn: &RustConnection) {
        if let Ok(c) = conn.get_geometry(self.root) {
            if let Ok(g) = c.reply() {
                self.screen_w = (g.width as i32).max(1);
                self.screen_h = (g.height as i32).max(1);
            }
        }
        let mut mons = Vec::new();
        if let Ok(c) = randr::get_monitors(conn, self.root, true) {
            if let Ok(rep) = c.reply() {
                for m in rep.monitors {
                    if m.width > 0 && m.height > 0 {
                        mons.push((m.x as i32, m.y as i32, m.width as i32, m.height as i32));
                    }
                }
            }
        }
        if mons.is_empty() {
            mons.push((0, 0, self.screen_w, self.screen_h));
        }
        self.monitors = mons;
        let fallback = Rect {
            x: 0,
            y: 0,
            width: self.screen_w,
            height: self.screen_h,
        };
        let (prim, _) = x11::primary_monitor(conn, self.root, fallback);
        self.primary_rect = (prim.x, prim.y, prim.width, prim.height);
    }

    pub fn covers_a_monitor(&self, x: i32, y: i32, w: i32, h: i32) -> bool {
        self.monitors
            .iter()
            .any(|&(mx, my, mw, mh)| x <= mx && y <= my && x + w >= mx + mw && y + h >= my + mh)
    }

    /// Resolve effective workarea `(x, y, w, h)` in screen pixels matching `bar.py` + `taskbar.py`:
    /// 1. Taskbar geometry file (`$NFUA_TASKBAR_GEOMETRY_FILE` or `$XDG_RUNTIME_DIR/nfua/taskbar/geometry.json`)
    /// 2. `_NET_WORKAREA` for current desktop
    /// 3. Cached primary monitor / full screen
    pub fn workarea_rect(&self, conn: &RustConnection) -> (i32, i32, i32, i32) {
        let scr = self.primary_rect;

        if let Some(wa) = read_taskbar_workarea(scr) {
            return wa;
        }
        // Check _NET_WORKAREA for current desktop
        let cur = self.current_desktop(conn) as usize;
        let wa_vals = self.get_u32_prop(conn, self.root, self.atoms.net_workarea, 256);
        let slice = if wa_vals.len() >= 4 * (cur + 1) {
            Some(&wa_vals[4 * cur..4 * cur + 4])
        } else if wa_vals.len() >= 4 {
            Some(&wa_vals[..4])
        } else {
            None
        };
        if let Some(v) = slice {
            let (wx, wy, ww, wh) = (v[0] as i32, v[1] as i32, v[2] as i32, v[3] as i32);
            if ww > 0 && wh > 0 {
                let x0 = wx.max(scr.0);
                let y0 = wy.max(scr.1);
                let x1 = (wx + ww).min(scr.0 + scr.2);
                let y1 = (wy + wh).min(scr.1 + scr.3);
                if x1 > x0 && y1 > y0 {
                    return (x0, y0, x1 - x0, y1 - y0);
                }
            }
        }
        scr
    }

    pub fn get_u32_prop(
        &self,
        conn: &RustConnection,
        win: Window,
        prop: Atom,
        max_len: u32,
    ) -> Vec<u32> {
        let Ok(c) = conn.get_property(false, win, prop, AtomEnum::ANY, 0, max_len) else {
            return Vec::new();
        };
        let Ok(r) = c.reply() else {
            return Vec::new();
        };
        if r.format != 32 {
            return Vec::new();
        }
        r.value32().map(|it| it.collect()).unwrap_or_default()
    }

    pub fn get_str_prop(&self, conn: &RustConnection, win: Window, prop: Atom) -> String {
        let Ok(c) = conn.get_property(false, win, prop, AtomEnum::ANY, 0, 1024) else {
            return String::new();
        };
        let Ok(r) = c.reply() else {
            return String::new();
        };
        if r.format != 8 || r.value.is_empty() {
            return String::new();
        }
        String::from_utf8_lossy(&r.value).into_owned()
    }

    /// Find the top-level X window (WM frame) holding `xid`, matching `x.py:frame_of`.
    pub fn frame_of(&mut self, conn: &RustConnection, xid: Window) -> Window {
        if let Some(&cached) = self.frame_cache.get(&xid) {
            return cached;
        }
        let mut w = xid;
        for _ in 0..8 {
            let Ok(c) = conn.query_tree(w) else {
                break;
            };
            let Ok(rep) = c.reply() else {
                break;
            };
            if rep.parent == 0 || rep.parent == rep.root {
                self.frame_cache.insert(xid, w);
                return w;
            }
            w = rep.parent;
        }
        self.frame_cache.insert(xid, xid);
        xid
    }

    pub fn client_list(&self, conn: &RustConnection, stacking: bool) -> Vec<Window> {
        let prop = if stacking {
            self.atoms.net_client_list_stacking
        } else {
            self.atoms.net_client_list
        };
        let list = self.get_u32_prop(conn, self.root, prop, 8192);
        if !list.is_empty() {
            return list.into_iter().filter(|&w| w != 0).collect();
        }
        // Fallback for bare Xvfb tests without a full EWMH WM: enumerate mapped top-level windows!
        if let Ok(c) = conn.query_tree(self.root) {
            if let Ok(rep) = c.reply() {
                return rep
                    .children
                    .into_iter()
                    .filter(|&w| {
                        conn.get_window_attributes(w)
                            .ok()
                            .and_then(|ck| ck.reply().ok())
                            .map(|a| !a.override_redirect && a.map_state == MapState::VIEWABLE)
                            .unwrap_or(false)
                    })
                    .collect();
            }
        }
        Vec::new()
    }

    pub fn note_active(&mut self, conn: &RustConnection) -> Window {
        let got = self.get_u32_prop(conn, self.root, self.atoms.net_active_window, 2);
        let a = got.first().copied().unwrap_or(0);
        self.active = a;
        if a != 0 {
            self.mru.retain(|&w| w != a);
            self.mru.insert(0, a);
            self.mru.truncate(512);
        }
        a
    }

    /// Whether the active window fills a monitor.
    pub fn active_is_fullscreen(&mut self, conn: &RustConnection, skip_self: Window) -> bool {
        let active = self.active;
        self.enumerate(conn, false, skip_self).iter().any(|w| w.xid == active && w.fullscreen)
    }

    pub fn prune(&mut self, conn: &RustConnection) {
        let have: HashSet<Window> = self.client_list(conn, false).into_iter().collect();
        self.mru.retain(|w| have.contains(w));
        self.thumbs.retain(|w, _| have.contains(w));
        self.icons.retain(|(w, _), _| have.contains(w));
        self.frame_cache.retain(|w, _| have.contains(w));
    }

    pub fn win_info(&mut self, conn: &RustConnection, xid: Window, skip_self: Window) -> Option<WinInfo> {
        if xid == 0 || xid == skip_self {
            return None;
        }
        let mut frame = self.frame_of(conn, xid);
        // Pipeline ALL 11 X11 property + attribute + geometry requests in ONE roundtrip!
        let c_type = conn
            .get_property(false, xid, self.atoms.net_wm_window_type, AtomEnum::ANY, 0, 8)
            .ok()?;
        let c_state = conn
            .get_property(false, xid, self.atoms.net_wm_state, AtomEnum::ANY, 0, 16)
            .ok()?;
        let c_attrs = conn.get_window_attributes(frame).ok()?;
        let c_client_attrs = if frame != xid {
            Some(conn.get_window_attributes(xid).ok()?)
        } else {
            None
        };
        let c_geom = conn.get_geometry(frame).ok()?;
        let c_class = conn
            .get_property(false, xid, AtomEnum::WM_CLASS, AtomEnum::ANY, 0, 1024)
            .ok()?;
        let c_net_name = conn
            .get_property(false, xid, self.atoms.net_wm_name, AtomEnum::ANY, 0, 1024)
            .ok()?;
        let c_wm_name = conn
            .get_property(false, xid, AtomEnum::WM_NAME, AtomEnum::ANY, 0, 1024)
            .ok()?;
        let c_desk = conn
            .get_property(false, xid, self.atoms.net_wm_desktop, AtomEnum::ANY, 0, 2)
            .ok()?;
        let c_bypass = conn
            .get_property(false, xid, self.atoms.net_wm_bypass_compositor, AtomEnum::ANY, 0, 2)
            .ok()?;
        let c_kde = conn
            .get_property(false, xid, self.atoms.kde_desktop_file, AtomEnum::ANY, 0, 512)
            .ok()?;
        let c_gtk = conn
            .get_property(false, xid, self.atoms.gtk_application_id, AtomEnum::ANY, 0, 512)
            .ok()?;

        let types: Vec<u32> = c_type
            .reply()
            .ok()
            .filter(|r| r.format == 32)
            .and_then(|r| r.value32().map(|it| it.collect()))
            .unwrap_or_default();
        if types.first().is_some_and(|t| self.atoms.skip_types.contains(t)) {
            return None;
        }
        let state: Vec<u32> = c_state
            .reply()
            .ok()
            .filter(|r| r.format == 32)
            .and_then(|r| r.value32().map(|it| it.collect()))
            .unwrap_or_default();
        if state.contains(&self.atoms.state_skip_taskbar) {
            return None;
        }

        let (attrs, geom) = match (c_attrs.reply().ok(), c_geom.reply().ok()) {
            (Some(a), Some(g)) => (a, g),
            _ => {
                // Cached WM frame may have been destroyed by a live `nfua-wm --replace`;
                // evict stale entry and re-resolve once.
                self.frame_cache.remove(&xid);
                frame = self.frame_of(conn, xid);
                let a = conn.get_window_attributes(frame).ok()?.reply().ok()?;
                let g = conn.get_geometry(frame).ok()?.reply().ok()?;
                (a, g)
            }
        };
        let client_or = match c_client_attrs {
            Some(c) => c.reply().ok().is_some_and(|a| a.override_redirect),
            None => attrs.override_redirect,
        };
        if client_or {
            return None;
        }

        let wm_class_raw = c_class
            .reply()
            .ok()
            .filter(|r| r.format == 8 && !r.value.is_empty())
            .map(|r| String::from_utf8_lossy(&r.value).into_owned())
            .unwrap_or_default();
        let mut parts = wm_class_raw.split('\0');
        let wm_instance = parts.next().unwrap_or("").to_string();
        let wm_class = parts.next().unwrap_or("").to_string();

        let kde_hint = c_kde
            .reply()
            .ok()
            .filter(|r| r.format == 8 && !r.value.is_empty())
            .map(|r| String::from_utf8_lossy(&r.value).trim_matches('\0').to_string())
            .unwrap_or_default();
        let gtk_hint = c_gtk
            .reply()
            .ok()
            .filter(|r| r.format == 8 && !r.value.is_empty())
            .map(|r| String::from_utf8_lossy(&r.value).trim_matches('\0').to_string())
            .unwrap_or_default();
        let app_hint = if !kde_hint.is_empty() { kde_hint } else { gtk_hint };

        let t1 = c_net_name
            .reply()
            .ok()
            .filter(|r| r.format == 8 && !r.value.is_empty())
            .map(|r| String::from_utf8_lossy(&r.value).into_owned())
            .unwrap_or_default();
        // WM_NAME may be STRING (ISO-8859-1) or COMPOUND_TEXT, not just UTF-8 (legacy X apps).
        let t2 = c_wm_name
            .reply()
            .ok()
            .filter(|r| r.format == 8 && !r.value.is_empty())
            .map(|r| {
                crate::xtext::decode_text_property(
                    r.type_ == self.atoms.utf8_string,
                    r.type_ == u32::from(AtomEnum::STRING),
                    &r.value,
                )
            })
            .unwrap_or_default();
        let title = if !t1.trim().is_empty() {
            t1
        } else if !t2.trim().is_empty() {
            t2
        } else if !wm_class.is_empty() {
            wm_class.clone()
        } else {
            "Window".to_string()
        };

        let desktop = c_desk
            .reply()
            .ok()
            .filter(|r| r.format == 32)
            .and_then(|r| r.value32().and_then(|mut it| it.next()))
            .unwrap_or(ALL_DESKTOPS);
        let minimized = state.contains(&self.atoms.state_hidden);
        let fw = (geom.width as i32).max(1);
        let fh = (geom.height as i32).max(1);
        let fullscreen = state.contains(&self.atoms.state_fullscreen)
            || self.covers_a_monitor(geom.x as i32, geom.y as i32, fw, fh);
        let bypass = c_bypass
            .reply()
            .ok()
            .filter(|r| r.format == 32)
            .and_then(|r| r.value32().and_then(|mut it| it.next()))
            == Some(1);

        Some(WinInfo {
            xid,
            frame,
            title,
            wm_class,
            wm_instance,
            app_hint,
            desktop,
            minimized,
            fullscreen,
            bypass,
            mapped: attrs.map_state == MapState::VIEWABLE,
            w: fw,
            h: fh,
            geom_x: geom.x as i32,
            geom_y: geom.y as i32,
        })
    }

    pub fn enumerate(
        &mut self,
        conn: &RustConnection,
        this_workspace_only: bool,
        skip_self: Window,
    ) -> Vec<WinInfo> {
        let clients = self.client_list(conn, false);
        let have: HashSet<Window> = clients.iter().copied().collect();
        self.mru.retain(|w| have.contains(w));
        let mut ordered = self.mru.clone();
        let mut seen: HashSet<Window> = ordered.iter().copied().collect();

        let mut stacking = self.client_list(conn, true);
        stacking.reverse();
        for w in stacking.into_iter().chain(clients) {
            if have.contains(&w) && seen.insert(w) {
                ordered.push(w);
            }
        }

        let cur_desk = if this_workspace_only {
            self.get_u32_prop(conn, self.root, self.atoms.net_current_desktop, 2)
                .first()
                .copied()
        } else {
            None
        };

        let mut out = Vec::new();
        for xid in ordered {
            let Some(info) = self.win_info(conn, xid, skip_self) else {
                continue;
            };
            if let Some(cd) = cur_desk {
                if info.desktop != cd && info.desktop != ALL_DESKTOPS {
                    continue;
                }
            }
            out.push(info);
        }
        out
    }

    /// Return windows in bottom-to-top stacking order for Task View miniature desktop previews.
    pub fn stacking_order(&self, conn: &RustConnection, wins: &[WinInfo]) -> Vec<WinInfo> {
        let by_id: HashMap<Window, &WinInfo> = wins.iter().map(|w| (w.xid, w)).collect();
        let stack = self.client_list(conn, true);
        let mut out = Vec::with_capacity(wins.len());
        let mut seen = HashSet::new();
        for xid in stack {
            if let Some(w) = by_id.get(&xid) {
                if seen.insert(xid) {
                    out.push((*w).clone());
                }
            }
        }
        for w in wins {
            if seen.insert(w.xid) {
                out.push(w.clone());
            }
        }
        out
    }

    // -----------------------------------------------------------------------
    // Icon resolution matching `panel.py:Icons` + `apps.py`:
    //   1. Launcher icon (desktop file / gtk app id / WM_CLASS / WM_INSTANCE)
    //   2. Window's own `_NET_WM_ICON`
    //   3. Fallback theme icon `application-x-executable`
    // -----------------------------------------------------------------------

    pub fn icon_for(
        &mut self,
        conn: &RustConnection,
        win: &WinInfo,
        target_px: u32,
    ) -> Option<RgbaImage> {
        let key = (win.xid, target_px);
        if let Some(cached) = self.icons.get(&key) {
            return cached.clone();
        }
        let loaded = self
            .read_launcher_icon(win, target_px)
            .or_else(|| self.read_net_wm_icon(conn, win.xid, target_px))
            .or_else(|| self.fallback_executable_icon(target_px));
        self.icons.insert(key, loaded.clone());
        loaded
    }

    fn read_launcher_icon(&mut self, win: &WinInfo, target_px: u32) -> Option<RgbaImage> {
        let mut cands: Vec<&str> = Vec::new();
        if !win.app_hint.is_empty() {
            for line in win.app_hint.lines() {
                let t = line.trim();
                if !t.is_empty() {
                    cands.push(t);
                }
            }
        }
        if !win.wm_class.is_empty() {
            cands.push(win.wm_class.as_str());
        }
        if !win.wm_instance.is_empty() && win.wm_instance != win.wm_class {
            cands.push(win.wm_instance.as_str());
        }
        if cands.is_empty() {
            return None;
        }
        let pix = self.icon_loader.load_any(&cands, target_px)?;
        Some(rgba_to_bgra_image(&pix.rgba, pix.w, pix.h))
    }

    fn fallback_executable_icon(&mut self, target_px: u32) -> Option<RgbaImage> {
        if let Some(cached) = self.fallback_icons.get(&target_px) {
            return cached.clone();
        }
        let loaded = self
            .icon_loader
            .load("application-x-executable", target_px)
            .map(|pix| rgba_to_bgra_image(&pix.rgba, pix.w, pix.h));
        self.fallback_icons.insert(target_px, loaded.clone());
        loaded
    }

    fn read_net_wm_icon(
        &self,
        conn: &RustConnection,
        xid: Window,
        target_px: u32,
    ) -> Option<RgbaImage> {
        let data = self.get_u32_prop(conn, xid, self.atoms.net_wm_icon, 131_072);
        if data.len() < 3 {
            return None;
        }
        let mut pos = 0usize;
        let mut best: Option<(u32, u32, usize)> = None;
        while pos + 2 <= data.len() {
            let w = data[pos];
            let h = data[pos + 1];
            let count = (w as usize).saturating_mul(h as usize);
            if w == 0 || h == 0 || w > 1024 || h > 1024 || pos + 2 + count > data.len() {
                break;
            }
            let take = match best {
                None => true,
                Some((bw, _, _)) => (bw < target_px && w > bw) || (target_px <= w && w < bw),
            };
            if take {
                best = Some((w, h, pos + 2));
            }
            pos += 2 + count;
        }
        let (w, h, start) = best?;
        let count = (w as usize) * (h as usize);
        let mut bgra = Vec::with_capacity(count * 4);
        for &argb in &data[start..start + count] {
            let b = (argb & 0xff) as u8;
            let g = ((argb >> 8) & 0xff) as u8;
            let r = ((argb >> 16) & 0xff) as u8;
            let a = ((argb >> 24) & 0xff) as u8;
            bgra.extend_from_slice(&[b, g, r, a]);
        }
        Some(RgbaImage {
            width: w,
            height: h,
            bgra,
        })
    }

    // -----------------------------------------------------------------------
    // Thumbnails: snapshot, XComposite + XDamage watch, halving-step XRender
    // -----------------------------------------------------------------------

    pub fn fit_thumb(w: i32, h: i32, max_w: u32, max_h: u32) -> (u16, u16) {
        let fw = w.max(1) as f64;
        let fh = h.max(1) as f64;
        let k = ((max_w as f64) / fw).min((max_h as f64) / fh).min(1.0);
        let tw = ((fw * k).round() as u32).clamp(1, u16::MAX as u32) as u16;
        let th = ((fh * k).round() as u32).clamp(1, u16::MAX as u32) as u16;
        (tw, th)
    }

    /// Take a single direct screen snapshot of a visible window (no redirect).
    pub fn snapshot_window(
        &mut self,
        conn: &RustConnection,
        win: &WinInfo,
        max_w: u32,
        max_h: u32,
    ) -> bool {
        if !win.mapped || win.minimized {
            return false;
        }
        let (dst_w, dst_h) = Self::fit_thumb(win.w, win.h, max_w, max_h);
        if let Some(img) = self.shrink_drawable(conn, win.frame, dst_w, dst_h, false) {
            if is_valid_capture(&img.bgra, img.width as usize, img.height as usize) {
                self.thumbs.insert(win.xid, img);
                return true;
            }
        }
        false
    }

    /// Begin Composite redirect + Damage watch for `win` while panel/Task View is open.
    pub fn watch_window(&mut self, conn: &RustConnection, win: &WinInfo) -> bool {
        if !self.composite_ok
            || !win.mapped
            || win.minimized
            || win.fullscreen
            || win.bypass
            || self.watches.contains_key(&win.xid)
        {
            return false;
        }
        let redirect_ok = composite::redirect_window(conn, win.frame, Redirect::AUTOMATIC)
            .ok()
            .and_then(|c| c.check().ok())
            .is_some();
        if !redirect_ok {
            return false;
        }
        self.redirected.insert(win.frame);

        if self.damage_ok {
            if let Ok(dmg_id) = conn.generate_id() {
                let created = damage::create(conn, dmg_id, win.frame, ReportLevel::NON_EMPTY)
                    .ok()
                    .and_then(|c| c.check().ok())
                    .is_some();
                if created {
                    let now = Instant::now();
                    self.watches.insert(
                        win.xid,
                        DamageWatch {
                            frame: win.frame,
                            damage: dmg_id,
                            due: Some(now + Duration::from_millis(80)),
                            dirty: false,
                            first: true,
                            not_before: now,
                        },
                    );
                    self.by_frame.insert(win.frame, win.xid);
                    return true;
                }
            }
        }
        true
    }

    /// Record a `DamageNotify` event for `drawable`.
    pub fn on_damage(&mut self, drawable: Window) {
        let Some(&xid) = self.by_frame.get(&drawable) else {
            return;
        };
        if let Some(w) = self.watches.get_mut(&xid) {
            if !w.dirty {
                w.dirty = true;
                let now = Instant::now();
                let target = if w.first {
                    now + Duration::from_millis(40)
                } else {
                    now
                };
                let candidate = target.max(w.not_before);
                w.due = Some(match w.due {
                    Some(prev) => prev.min(candidate),
                    None => candidate,
                });
            }
        }
    }

    pub fn next_damage_due(&self) -> Option<Instant> {
        self.watches.values().filter_map(|w| w.due).min()
    }

    /// Refresh any due watched windows (bounded by `interval` and `budget`).
    /// Returns true if any thumbnail updated.
    pub fn refresh_due_thumbnails(
        &mut self,
        conn: &RustConnection,
        wins: &[WinInfo],
        target_dims: &[(u32, u32)],
        interval: Duration,
        budget: Duration,
    ) -> bool {
        let now = Instant::now();
        let due_ids: Vec<Window> = self
            .watches
            .iter()
            .filter_map(|(&xid, w)| w.due.filter(|&d| d <= now).map(|_| xid))
            .collect();
        if due_ids.is_empty() {
            return false;
        }
        let start = Instant::now();
        let mut updated = false;
        for (idx, win) in wins.iter().enumerate() {
            if !due_ids.contains(&win.xid) {
                continue;
            }
            let Some(watch) = self.watches.get_mut(&win.xid) else {
                continue;
            };
            watch.dirty = false;
            watch.first = false;
            watch.due = None;
            let frame = watch.frame;
            let dmg = watch.damage;
            let _ = damage::subtract(conn, dmg, 0u32, 0u32);

            let (box_w, box_h) = target_dims.get(idx).copied().unwrap_or((360, 220));
            let t0 = Instant::now();
            if let Ok(Ok(attrs)) = conn.get_window_attributes(frame).map(|c| c.reply()) {
                if attrs.map_state == MapState::VIEWABLE {
                    if let Ok(Ok(geom)) = conn.get_geometry(frame).map(|c| c.reply()) {
                        let (dst_w, dst_h) =
                            Self::fit_thumb(geom.width as i32, geom.height as i32, box_w, box_h);
                        if let Some(img) = self.shrink_drawable(conn, frame, dst_w, dst_h, true) {
                            if is_valid_capture(&img.bgra, img.width as usize, img.height as usize) {
                                self.thumbs.insert(win.xid, img);
                                updated = true;
                            }
                        }
                    }
                }
            }
            let cost = t0.elapsed();
            self.captures_session += 1;
            self.capture_ms_session += cost.as_secs_f64() * 1000.0;
            if let Some(watch) = self.watches.get_mut(&win.xid) {
                let min_gap = interval.max(cost.saturating_mul(3));
                watch.not_before = Instant::now() + min_gap;
            }
            if start.elapsed() >= budget {
                break;
            }
        }
        updated
    }

    /// Capture initial thumbnails for all mapped non-minimized windows (used on demand).
    #[allow(dead_code)]
    pub fn capture_thumbnails(
        &mut self,
        conn: &RustConnection,
        wins: &[WinInfo],
        target_dims: &[(u32, u32)],
        live: bool,
        only_missing: bool,
    ) {
        let composited = x11::compositor_running(conn, self.screen_num);
        let active_bypass = wins
            .iter()
            .find(|w| w.xid == self.active)
            .is_some_and(|w| w.fullscreen || w.bypass);
        let reuse_cached = !composited && active_bypass;

        for (idx, w) in wins.iter().enumerate() {
            if !w.mapped || w.minimized {
                continue;
            }
            if only_missing && self.thumbs.contains_key(&w.xid) {
                continue;
            }
            if reuse_cached && self.thumbs.contains_key(&w.xid) {
                continue;
            }
            let can_redirect = live && self.composite_ok && !w.fullscreen && !w.bypass;
            let named = if can_redirect {
                self.watch_window(conn, w);
                self.redirected.contains(&w.frame)
            } else {
                false
            };

            let (box_w, box_h) = target_dims.get(idx).copied().unwrap_or((360, 220));
            let (dst_w, dst_h) = Self::fit_thumb(w.w, w.h, box_w, box_h);
            let t0 = Instant::now();
            let got = self
                .shrink_drawable(conn, w.frame, dst_w, dst_h, named)
                .or_else(|| {
                    if named {
                        self.shrink_drawable(conn, w.frame, dst_w, dst_h, false)
                    } else {
                        None
                    }
                });
            if let Some(img) = got {
                if is_valid_capture(&img.bgra, img.width as usize, img.height as usize) {
                    self.thumbs.insert(w.xid, img);
                }
            }
            self.captures_session += 1;
            self.capture_ms_session += t0.elapsed().as_secs_f64() * 1000.0;
        }
    }

    /// Capture a single window's thumbnail (with optional Composite + Damage watch).
    /// Returns true if a new valid thumbnail was stored.
    pub fn capture_one_thumbnail(
        &mut self,
        conn: &RustConnection,
        w: &WinInfo,
        box_w: u32,
        box_h: u32,
        live: bool,
    ) -> bool {
        if !w.mapped || w.minimized {
            return false;
        }
        let composited = x11::compositor_running(conn, self.screen_num);
        let can_redirect = live && self.composite_ok && !w.fullscreen && !w.bypass;
        if !composited && (w.fullscreen || w.bypass) && self.thumbs.contains_key(&w.xid) {
            return false;
        }
        let named = if can_redirect {
            self.watch_window(conn, w);
            self.redirected.contains(&w.frame)
        } else {
            false
        };
        let (dst_w, dst_h) = Self::fit_thumb(w.w, w.h, box_w, box_h);
        let t0 = Instant::now();
        let got = self
            .shrink_drawable(conn, w.frame, dst_w, dst_h, named)
            .or_else(|| {
                if named {
                    self.shrink_drawable(conn, w.frame, dst_w, dst_h, false)
                } else {
                    None
                }
            });
        self.captures_session += 1;
        self.capture_ms_session += t0.elapsed().as_secs_f64() * 1000.0;
        if let Some(img) = got {
            if is_valid_capture(&img.bgra, img.width as usize, img.height as usize) {
                self.thumbs.insert(w.xid, img);
                return true;
            }
        }
        false
    }

    /// Multi-step halving XRender downscale matching `x.py:shrink`, with `GetImage` fallback.
    fn shrink_drawable(
        &self,
        conn: &RustConnection,
        frame: Window,
        dst_w: u16,
        dst_h: u16,
        named: bool,
    ) -> Option<RgbaImage> {
        let attrs = conn.get_window_attributes(frame).ok()?.reply().ok()?;
        if attrs.map_state != MapState::VIEWABLE {
            return None;
        }
        let geom = conn.get_geometry(frame).ok()?.reply().ok()?;
        if geom.width < 8 || geom.height < 8 {
            return None;
        }
        let src_fmt = self
            .visual_formats
            .get(&attrs.visual)
            .copied()
            .or(self.render_format)?;
        let dst_fmt = self.render_format?;

        let named_pm = if named {
            let pm = conn.generate_id().ok()?;
            if composite::name_window_pixmap(conn, frame, pm)
                .ok()
                .and_then(|c| c.check().ok())
                .is_some()
            {
                Some(pm)
            } else {
                None
            }
        } else {
            None
        };

        let mut pictures = Vec::new();
        let mut pixmaps = Vec::new();

        let result = (|| -> Option<RgbaImage> {
            let src_pic = conn.generate_id().ok()?;
            let src_drawable = named_pm.unwrap_or(frame);
            render::create_picture(
                conn,
                src_pic,
                src_drawable,
                src_fmt,
                &CreatePictureAux::new().subwindowmode(SubwindowMode::INCLUDE_INFERIORS),
            )
            .ok()?;
            pictures.push(src_pic);

            let mut cur_pic = src_pic;
            let mut sw = geom.width as u32;
            let mut sh = geom.height as u32;

            loop {
                let last = sw <= (dst_w as u32) * 2 && sh <= (dst_h as u32) * 2;
                let dw = if last {
                    dst_w
                } else {
                    (sw.div_ceil(2)).max(1) as u16
                };
                let dh = if last {
                    dst_h
                } else {
                    (sh.div_ceil(2)).max(1) as u16
                };
                let pm = conn.generate_id().ok()?;
                conn.create_pixmap(self.depth, pm, self.root, dw, dh).ok()?;
                pixmaps.push(pm);
                let dpic = conn.generate_id().ok()?;
                render::create_picture(conn, dpic, pm, dst_fmt, &CreatePictureAux::new()).ok()?;
                pictures.push(dpic);

                let sx: Fixed = (((sw as f64) / (dw as f64)) * 65536.0) as Fixed;
                let sy: Fixed = (((sh as f64) / (dh as f64)) * 65536.0) as Fixed;
                let xform = Transform {
                    matrix11: sx,
                    matrix12: 0,
                    matrix13: 0,
                    matrix21: 0,
                    matrix22: sy,
                    matrix23: 0,
                    matrix31: 0,
                    matrix32: 0,
                    matrix33: 65536,
                };
                let _ = render::set_picture_transform(conn, cur_pic, xform);
                let _ = render::set_picture_filter(conn, cur_pic, b"bilinear", &[]);
                render::composite(
                    conn,
                    PictOp::SRC,
                    cur_pic,
                    0u32,
                    dpic,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    dw,
                    dh,
                )
                .ok()?;

                cur_pic = dpic;
                sw = dw as u32;
                sh = dh as u32;
                if last {
                    break;
                }
            }

            let last_pm = *pixmaps.last()?;
            let rep = conn
                .get_image(ImageFormat::Z_PIXMAP, last_pm, 0, 0, dst_w, dst_h, !0u32)
                .ok()?
                .reply()
                .ok()?;
            let expected = (dst_w as usize) * (dst_h as usize) * 4;
            if rep.data.len() >= expected {
                Some(RgbaImage {
                    width: dst_w as u32,
                    height: dst_h as u32,
                    bgra: rep.data[..expected].to_vec(),
                })
            } else {
                None
            }
        })();

        for pic in pictures {
            let _ = render::free_picture(conn, pic);
        }
        for pm in pixmaps {
            let _ = conn.free_pixmap(pm);
        }
        if let Some(pm) = named_pm {
            let _ = conn.free_pixmap(pm);
        }
        let _ = conn.flush();

        if result.is_some() {
            return result;
        }

        // Plain GetImage fallback for small windows if XRender fails
        if (geom.width as u32) * (geom.height as u32) <= 640 * 480 {
            if let Ok(Ok(rep)) = conn
                .get_image(
                    ImageFormat::Z_PIXMAP,
                    frame,
                    0,
                    0,
                    geom.width,
                    geom.height,
                    !0u32,
                )
                .map(|c| c.reply())
            {
                let expected = (geom.width as usize) * (geom.height as usize) * 4;
                if rep.data.len() >= expected {
                    return Some(RgbaImage {
                        width: geom.width as u32,
                        height: geom.height as u32,
                        bgra: rep.data[..expected].to_vec(),
                    });
                }
            }
        }
        None
    }

    /// Immediately release all Composite redirects & Damage watches (called on hide / close / quit).
    pub fn unredirect_all(&mut self, conn: &RustConnection) {
        for (_, w) in self.watches.drain() {
            let _ = damage::destroy(conn, w.damage);
        }
        self.by_frame.clear();
        for frame in self.redirected.drain() {
            let _ = composite::unredirect_window(conn, frame, Redirect::AUTOMATIC);
        }
        let _ = conn.sync();
    }

    /// Release cached thumbnails for mapped non-minimized windows when hidden so idle RSS/PSS
    /// stays minimal (minimized/unmapped windows keep their last snapshot so they still show a
    /// preview next time!).
    pub fn release_idle_thumbs(&mut self, keep_xids: &HashSet<Window>) {
        self.thumbs.retain(|xid, _| keep_xids.contains(xid));
        self.thumbs.shrink_to_fit();
    }

    pub fn forget_window(&mut self, conn: &RustConnection, xid: Window) {
        if let Some(w) = self.watches.remove(&xid) {
            self.by_frame.remove(&w.frame);
            let _ = damage::destroy(conn, w.damage);
            if self.redirected.remove(&w.frame) {
                let _ = composite::unredirect_window(conn, w.frame, Redirect::AUTOMATIC);
            }
        }
        self.frame_cache.remove(&xid);
        self.thumbs.remove(&xid);
        self.icons.retain(|(id, _), _| *id != xid);
    }

    // -----------------------------------------------------------------------
    // Window & Virtual Desktop EWMH actions
    // -----------------------------------------------------------------------

    pub fn send_root_client_message(
        &self,
        conn: &RustConnection,
        target: Window,
        msg_type: Atom,
        data: [u32; 5],
    ) {
        let ev = ClientMessageEvent::new(32, target, msg_type, data);
        let _ = conn.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ev,
        );
        let _ = conn.flush();
    }

    pub fn activate(&self, conn: &RustConnection, win: &WinInfo, timestamp: u32) {
        if win.desktop != ALL_DESKTOPS {
            let cur = self
                .get_u32_prop(conn, self.root, self.atoms.net_current_desktop, 2)
                .first()
                .copied();
            if cur.is_some_and(|c| c != win.desktop) {
                self.send_root_client_message(
                    conn,
                    self.root,
                    self.atoms.net_current_desktop,
                    [win.desktop, timestamp, 0, 0, 0],
                );
            }
        }
        self.send_root_client_message(
            conn,
            win.xid,
            self.atoms.net_active_window,
            [2, timestamp, 0, 0, 0],
        );
        // Also raise + set_input_focus fallback when running under bare Xvfb (no WM)
        let _ = conn.configure_window(
            win.xid,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        );
        let _ = conn.flush();
    }

    pub fn close_window(&self, conn: &RustConnection, win: &WinInfo, timestamp: u32) {
        self.send_root_client_message(
            conn,
            win.xid,
            self.atoms.net_close_window,
            [timestamp, 2, 0, 0, 0],
        );
    }

    pub fn snap_place(
        &self,
        conn: &RustConnection,
        win: &WinInfo,
        free: (i32, i32, i32, i32),
        tile: Option<(u32, u32, u32, u32, u32)>,
        timestamp: u32,
    ) {
        if let Some((x0, y0, x1, y1, packed)) = tile {
            let supported = self.get_u32_prop(conn, self.root, self.atoms.net_supported, 256);
            if supported.contains(&self.atoms.nfua_wm_snap_rect) {
                self.send_root_client_message(
                    conn,
                    win.xid,
                    self.atoms.nfua_wm_snap_rect,
                    [x0, y0, x1, y1, packed | (1 << 16)],
                );
                return;
            }
        }
        let ext = self.get_u32_prop(conn, win.xid, self.atoms.net_frame_extents, 4);
        let left = ext.first().copied().unwrap_or(0) as i32;
        let right = ext.get(1).copied().unwrap_or(0) as i32;
        let top = ext.get(2).copied().unwrap_or(0) as i32;
        let bottom = ext.get(3).copied().unwrap_or(0) as i32;
        let state = self.get_u32_prop(conn, win.xid, self.atoms.net_wm_state, 16);
        if state.contains(&self.atoms.state_max_vert) || state.contains(&self.atoms.state_max_horz)
        {
            self.send_root_client_message(
                conn,
                win.xid,
                self.atoms.net_wm_state,
                [0, self.atoms.state_max_vert, self.atoms.state_max_horz, 2, 0],
            );
        }
        self.activate(conn, win, timestamp);
        let flags: u32 = 1 | (0xF << 8) | (2 << 12);
        let cw = (free.2 - left - right).max(1) as u32;
        let ch = (free.3 - top - bottom).max(1) as u32;
        self.send_root_client_message(
            conn,
            win.xid,
            self.atoms.net_moveresize_window,
            [flags, free.0 as u32, free.1 as u32, cw, ch],
        );
    }

    pub fn desktop_count(&self, conn: &RustConnection) -> u32 {
        self.get_u32_prop(conn, self.root, self.atoms.net_number_of_desktops, 2)
            .first()
            .copied()
            .unwrap_or(1)
            .max(1)
    }

    pub fn current_desktop(&self, conn: &RustConnection) -> u32 {
        self.get_u32_prop(conn, self.root, self.atoms.net_current_desktop, 2)
            .first()
            .copied()
            .unwrap_or(0)
    }

    pub fn desktop_labels(&self, conn: &RustConnection) -> Vec<String> {
        let count = self.desktop_count(conn) as usize;
        let raw = self.get_str_prop(conn, self.root, self.atoms.net_desktop_names);
        let names: Vec<&str> = if raw.is_empty() {
            Vec::new()
        } else {
            raw.split('\0').collect()
        };
        (0..count)
            .map(|i| {
                let n = names.get(i).map(|s| s.trim()).unwrap_or("");
                if !n.is_empty() && !is_default_desktop_name(n) {
                    n.to_string()
                } else {
                    format!("{} {}", i18n::t(MsgKey::Desktop), i + 1)
                }
            })
            .collect()
    }

    pub fn switch_desktop(&self, conn: &RustConnection, idx: u32, timestamp: u32) -> bool {
        let n = self.desktop_count(conn);
        let cur = self.current_desktop(conn);
        if idx < n && idx != cur {
            self.send_root_client_message(
                conn,
                self.root,
                self.atoms.net_current_desktop,
                [idx, timestamp, 0, 0, 0],
            );
            true
        } else {
            false
        }
    }

    pub fn move_window_to_desktop(&self, conn: &RustConnection, xid: Window, desk: u32) {
        self.send_root_client_message(conn, xid, self.atoms.net_wm_desktop, [desk, 2, 0, 0, 0]);
    }

    pub fn add_desktop(&self, conn: &RustConnection) -> u32 {
        let n = self.desktop_count(conn);
        self.send_root_client_message(
            conn,
            self.root,
            self.atoms.net_number_of_desktops,
            [n + 1, 0, 0, 0, 0],
        );
        n
    }

    pub fn rename_desktop(&self, conn: &RustConnection, idx: usize, new_name: &str) -> bool {
        let count = self.desktop_count(conn) as usize;
        if idx >= count {
            return false;
        }
        let raw = self.get_str_prop(conn, self.root, self.atoms.net_desktop_names);
        let existing: Vec<&str> = if raw.is_empty() {
            Vec::new()
        } else {
            raw.split('\0').collect()
        };
        let mut full: Vec<String> = (0..count)
            .map(|i| {
                existing
                    .get(i)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| format!("Workspace {}", i + 1))
            })
            .collect();
        let cleaned: String = new_name
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(100)
            .collect();
        full[idx] = if cleaned.is_empty() {
            format!("Workspace {}", idx + 1)
        } else {
            cleaned
        };
        let encoded = encode_desktop_names(&full);
        let ok = conn
            .change_property8(
                x11rb::protocol::xproto::PropMode::REPLACE,
                self.root,
                self.atoms.net_desktop_names,
                self.atoms.utf8_string,
                &encoded,
            )
            .is_ok();
        let _ = conn.flush();

        // Also update xfwm4 xfconf workspace_names in live desktop sessions (xfwm4 re-publishes from it)
        if !paths::in_test() && !paths::in_automation() && !nfua_common_rs::session::nfua_wm_active() {
            let mut args: Vec<String> = vec![
                "-c".into(),
                "xfwm4".into(),
                "-p".into(),
                "/general/workspace_names".into(),
            ];
            for n in &full {
                args.push("-t".into());
                args.push("string".into());
                args.push("-s".into());
                args.push(n.clone());
            }
            let rc = std::process::Command::new("xfconf-query")
                .args(&args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .ok()
                .and_then(|s| s.code());
            if rc != Some(0) {
                let mut args_n = args;
                args_n.insert(4, "-n".into());
                let _ = std::process::Command::new("xfconf-query")
                    .args(&args_n)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
        ok
    }

    pub fn remove_desktop(&self, conn: &RustConnection, k: u32, timestamp: u32) -> bool {
        let n = self.desktop_count(conn);
        if n <= 1 || k >= n {
            return false;
        }
        let target = if k > 0 { k - 1 } else { 1 };
        let cur = self.current_desktop(conn);
        let mut newcur = if cur == k { target } else { cur };
        if newcur > k {
            newcur -= 1;
        }
        if cur == k && k > 0 {
            self.send_root_client_message(
                conn,
                self.root,
                self.atoms.net_current_desktop,
                [newcur, timestamp, 0, 0, 0],
            );
        }
        for xid in self.client_list(conn, false) {
            let d = self
                .get_u32_prop(conn, xid, self.atoms.net_wm_desktop, 2)
                .first()
                .copied()
                .unwrap_or(ALL_DESKTOPS);
            if d == ALL_DESKTOPS || d >= n {
                continue;
            }
            let mut new_d = if d == k { target } else { d };
            if new_d > k {
                new_d -= 1;
            }
            if new_d != d {
                self.move_window_to_desktop(conn, xid, new_d);
            }
        }
        if newcur != cur && !(cur == k && k > 0) {
            self.send_root_client_message(
                conn,
                self.root,
                self.atoms.net_current_desktop,
                [newcur, timestamp, 0, 0, 0],
            );
        }
        self.send_root_client_message(
            conn,
            self.root,
            self.atoms.net_number_of_desktops,
            [n - 1, 0, 0, 0, 0],
        );
        true
    }
}

/// Encode a list of virtual desktop names as a null-terminated UTF-8 byte sequence
/// matching the EWMH `_NET_DESKTOP_NAMES` property format.
pub fn encode_desktop_names(names: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    for name in names {
        for b in name.as_bytes() {
            if *b != 0 {
                out.push(*b);
            }
        }
        out.push(0);
    }
    out
}

fn is_default_desktop_name(s: &str) -> bool {
    let rest = s
        .strip_prefix("Workspace ")
        .or_else(|| s.strip_prefix("Desktop "));
    rest.is_some_and(|num| !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()))
}

fn rgba_to_bgra_image(rgba: &[u8], w: u32, h: u32) -> RgbaImage {
    let mut bgra = vec![0u8; rgba.len()];
    for (src, dst) in rgba.as_chunks::<4>().0.iter().zip(bgra.as_chunks_mut::<4>().0.iter_mut()) {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = src[3];
    }
    RgbaImage {
        width: w,
        height: h,
        bgra,
    }
}

/// Read `$NFUA_TASKBAR_GEOMETRY_FILE` or `$XDG_RUNTIME_DIR/nfua/taskbar/geometry.json`
/// and clip its `workarea` rectangle to `screen` (`bar.py:workarea`).
fn read_taskbar_workarea(screen: (i32, i32, i32, i32)) -> Option<(i32, i32, i32, i32)> {
    let path = env::var("NFUA_TASKBAR_GEOMETRY_FILE")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::runtime_dir().join("nfua").join("taskbar").join("geometry.json"));
    let text = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&text).ok()?;
    let obj = val.as_object()?;
    if obj.get("version").and_then(Value::as_i64).unwrap_or(1) > 1 {
        return None;
    }
    let arr = obj.get("workarea")?.as_array()?;
    if arr.len() != 4 {
        return None;
    }
    let x = arr[0].as_i64()? as i32;
    let y = arr[1].as_i64()? as i32;
    let w = arr[2].as_i64()? as i32;
    let h = arr[3].as_i64()? as i32;
    let x0 = x.max(screen.0);
    let y0 = y.max(screen.1);
    let x1 = (x + w).min(screen.0 + screen.2);
    let y1 = (y + h).min(screen.1 + screen.3);
    if x1 > x0 && y1 > y0 {
        Some((x0, y0, x1 - x0, y1 - y0))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_valid_capture_rejects_black_and_snow() {
        let black = vec![0u8; 32 * 32 * 4];
        assert!(!is_valid_capture(&black, 32, 32));

        let mut solid = vec![0u8; 32 * 32 * 4];
        for px in solid.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[0x5f, 0x3a, 0x1e, 0xff]);
        }
        assert!(is_valid_capture(&solid, 32, 32));

        // Checkerboard extreme RGB snow (>95% sharp jumps)
        let mut snow = vec![0u8; 32 * 32 * 4];
        for y in 0..32 {
            for x in 0..32 {
                let off = (y * 32 + x) * 4;
                if (x + y) % 2 == 0 {
                    snow[off..off + 4].copy_from_slice(&[10, 10, 10, 255]);
                } else {
                    snow[off..off + 4].copy_from_slice(&[240, 240, 240, 255]);
                }
            }
        }
        assert!(!is_valid_capture(&snow, 32, 32));
    }

    #[test]
    fn test_default_desktop_name_detection() {
        assert!(is_default_desktop_name("Workspace 1"));
        assert!(is_default_desktop_name("Desktop 12"));
        assert!(!is_default_desktop_name("Gaming"));
        assert!(!is_default_desktop_name("Workspace X"));
    }
}
