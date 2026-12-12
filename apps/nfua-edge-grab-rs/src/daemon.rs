//! Full X11 event-driven Edge Resize Zone, Vertical Maximize, Snap Assist,
//! Compositor-Switch Size Keeping, No-Invisible-Borders, and Fullscreen-Gate daemon.

use std::env;
use std::os::fd::AsRawFd;
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::x11::PointerGrabGuard;
use nfua_common_rs::xcursor::CursorManager;
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, NotifyMask as RrNotifyMask};
use x11rb::protocol::xfixes::{self, SelectionEvent, SelectionEventMask};
use x11rb::protocol::xinput::{self, EventMask as XiMaskStruct, XIEventMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt, CreateWindowAux,
    EventMask, KeyButMask, MapState, NotifyMode, PropMode, StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;
use x11rb::CURRENT_TIME;

use crate::geometry::{
    apply_strut_to_monitors, edge_at, is_vertical_resize_valid, pick_monitor_workarea,
    tile_area_in_workarea, zone_at, Dir, Frame, Rect, MOVERESIZE_CANCEL,
};
use crate::preview::SnapPreview;
use crate::scale::{self, ZoneSizes};
use crate::settings;
use crate::snap::SnapAssist;
use crate::xwait;

const DRAG_START: i32 = 3;
const RES_CACHE_CAP: usize = 128;
const KEEP_WINDOW_MS: f64 = 3000.0;
const KEEP_SETTLE_MS: f64 = 120.0;

/// Clamp an untrusted X11 CARDINAL to the 16-bit coordinate range (`0..=0xFFFF`).
fn clamp_card(v: u32) -> i32 {
    v.min(0xFFFF) as i32
}

/// True when `_NET_WM_NAME` identifies `nfua-wm` (which handles resize grips and snapping natively).
fn is_nfua_wm_name(raw: &[u8]) -> bool {
    let name = raw.split(|&b| b == 0).next().unwrap_or(&[]);
    name == b"nfua-wm"
}

/// True when edge-grab should gate (`XI_RawMotion` off, strip hidden):
/// either `nfua-wm` is the active WM, root `_NFUA_FULLSCREEN_ACTIVE == 1`, or the EWMH active window
/// covers a monitor / has `_NET_WM_STATE_FULLSCREEN`.
fn should_gate_active(nfua_wm_active: bool, fs_prop_active: bool, ewmh_fullscreen: bool) -> bool {
    nfua_wm_active || fs_prop_active || ewmh_fullscreen
}

struct Atoms {
    client_list: Atom,
    allowed: Atom,
    resize: Atom,
    state: Atom,
    full: Atom,
    maxv: Atom,
    maxh: Atom,
    hidden: Atom,
    wtype: Atom,
    normal: Atom,
    dialog: Atom,
    utility: Atom,
    type_desktop: Atom,
    type_dock: Atom,
    moveresize: Atom,
    moveresize_window: Atom,
    touch: Atom,
    workarea: Atom,
    strut: Atom,
    strut_partial: Atom,
    active_window: Atom,
    motif_hints: Atom,
    gtk_ext: Atom,
    net_fe: Atom,
    supported: Atom,
    cm: Atom,
    fullscreen_active: Atom,
    supporting_wm_check: Atom,
    wm_name: Atom,
    utf8_string: Atom,
}

impl Atoms {
    fn intern(conn: &RustConnection, screen_num: usize) -> Result<Self, String> {
        let cm_name = format!("_NET_WM_CM_S{screen_num}");
        let names: [&[u8]; 30] = [
            b"_NET_CLIENT_LIST",
            b"_NET_WM_ALLOWED_ACTIONS",
            b"_NET_WM_ACTION_RESIZE",
            b"_NET_WM_STATE",
            b"_NET_WM_STATE_FULLSCREEN",
            b"_NET_WM_STATE_MAXIMIZED_VERT",
            b"_NET_WM_STATE_MAXIMIZED_HORZ",
            b"_NET_WM_STATE_HIDDEN",
            b"_NET_WM_WINDOW_TYPE",
            b"_NET_WM_WINDOW_TYPE_NORMAL",
            b"_NET_WM_WINDOW_TYPE_DIALOG",
            b"_NET_WM_WINDOW_TYPE_UTILITY",
            b"_NET_WM_WINDOW_TYPE_DESKTOP",
            b"_NET_WM_WINDOW_TYPE_DOCK",
            b"_NET_WM_MOVERESIZE",
            b"_NET_MOVERESIZE_WINDOW",
            b"_EDGE_GRAB_TIME",
            b"_NET_WORKAREA",
            b"_NET_WM_STRUT",
            b"_NET_WM_STRUT_PARTIAL",
            b"_NET_ACTIVE_WINDOW",
            b"_MOTIF_WM_HINTS",
            b"_GTK_FRAME_EXTENTS",
            b"_NET_FRAME_EXTENTS",
            b"_NET_SUPPORTED",
            cm_name.as_bytes(),
            b"_NFUA_FULLSCREEN_ACTIVE",
            b"_NET_SUPPORTING_WM_CHECK",
            b"_NET_WM_NAME",
            b"UTF8_STRING",
        ];
        let mut cookies = Vec::with_capacity(names.len());
        for &n in &names {
            cookies.push(conn.intern_atom(false, n).map_err(|e| format!("intern: {e}"))?);
        }
        let mut a = Vec::with_capacity(names.len());
        for c in cookies {
            a.push(c.reply().map_err(|e| format!("intern reply: {e}"))?.atom);
        }
        Ok(Self {
            client_list: a[0],
            allowed: a[1],
            resize: a[2],
            state: a[3],
            full: a[4],
            maxv: a[5],
            maxh: a[6],
            hidden: a[7],
            wtype: a[8],
            normal: a[9],
            dialog: a[10],
            utility: a[11],
            type_desktop: a[12],
            type_dock: a[13],
            moveresize: a[14],
            moveresize_window: a[15],
            touch: a[16],
            workarea: a[17],
            strut: a[18],
            strut_partial: a[19],
            active_window: a[20],
            motif_hints: a[21],
            gtk_ext: a[22],
            net_fe: a[23],
            supported: a[24],
            cm: a[25],
            fullscreen_active: a[26],
            supporting_wm_check: a[27],
            wm_name: a[28],
            utf8_string: a[29],
        })
    }
}

/// RAII Linux `signalfd` wrapper for SIGTERM / SIGINT / SIGHUP (zero lost signals, zero idle wakeups).
struct SignalFd {
    fd: libc::c_int,
}

impl SignalFd {
    fn new() -> Option<Self> {
        unsafe {
            let mut mask: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, libc::SIGTERM);
            libc::sigaddset(&mut mask, libc::SIGINT);
            libc::sigaddset(&mut mask, libc::SIGHUP);
            if libc::sigprocmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut()) != 0 {
                return None;
            }
            let fd = libc::signalfd(-1, &mask, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC);
            if fd < 0 {
                // Never leave SIGTERM / SIGINT / SIGHUP blocked without a reader:
                // the daemon would then ignore `systemctl stop` forever.
                libc::sigprocmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut());
                return None;
            }
            Some(Self { fd })
        }
    }

    fn raw_fd(&self) -> libc::c_int {
        self.fd
    }

    fn drain_signal(&self) -> bool {
        let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
        let sz = std::mem::size_of::<libc::signalfd_siginfo>();
        let n = unsafe {
            libc::read(
                self.fd,
                (&mut info as *mut libc::signalfd_siginfo).cast::<libc::c_void>(),
                sz,
            )
        };
        n == sz as isize
    }
}

impl Drop for SignalFd {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
            self.fd = -1;
        }
    }
}

#[derive(Clone, Copy)]
struct Kid {
    win: Window,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    mapped: bool,
    input_output: Option<bool>, // Some(true)=InputOutput, Some(false)=InputOnly, None=unknown
    need: bool,
    norect: bool,
    serial: u64,
    seen: bool,
}

#[derive(Clone, Copy)]
struct Track {
    client: Window,
    frame: Window,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    ext: [i32; 4],
    pending: bool,
    vis: Rect,
    old_ext: [i32; 4],
    check_ms: f64,
    quiet_until: f64,
    fe: [i32; 4],
    have_fe: bool,
}

#[derive(Clone, Copy, Default)]
struct ResEntry {
    win: Window,
    val: bool,
    stamp: u64,
}

#[derive(Clone, Copy)]
struct PendingPress {
    x: i32,
    y: i32,
    dir: Dir,
    client: Window,
}

#[derive(Clone, Copy, Default)]
struct DragState {
    active: bool,
    edge: Option<Dir>,
    client: Window,
    frame: Window,
    px: i32,
    py: i32,
    fx: i32,
    fy: i32,
    fw: i32,
    fh: i32,
}

#[derive(Clone, Copy, Default)]
struct LastClick {
    client: Window,
    edge: Option<Dir>,
    x: i32,
    y: i32,
    time: u32,
}

struct Daemon {
    conn: RustConnection,
    screen_num: usize,
    root: Window,
    atoms: Atoms,
    strip: Window,
    preview: SnapPreview,
    cursors: CursorManager,
    sizes: ZoneSizes,
    debug: i32,
    epoch: Instant,

    rr_ok: bool,
    xf_ok: bool,

    // Stacking & caches
    frames: Vec<Frame>,
    others: Vec<Rect>,
    stack: Vec<Window>,
    kids: Vec<Kid>,
    tracks: Vec<Track>,
    clist: Vec<Window>,
    track_retry: bool,
    dirty: bool,
    pending: bool,

    // Pointer cache
    ptr_known: bool,
    ptr_x: i32,
    ptr_y: i32,

    // Strip state
    shown: bool,
    cur_dir: Option<Dir>,
    cur_client: Window,
    cur_frame: Window,
    cur_piece: Rect,
    pend: Option<PendingPress>,
    handed_client: Window,
    stuck_check_ms: f64,

    // Vertical maximize drag
    drag: DragState,
    drag_moved: bool,
    last_click: LastClick,

    // Workarea & RandR monitors
    wa_valid: bool,
    net_wa: Rect,
    mons: Vec<Rect>,
    mon_wa: Vec<Rect>,

    // Fullscreen / monitor-covering gate (Perf P0-2) & nfua-wm pause
    active_win: Window,
    active_frame: Window,
    gated: Option<bool>,
    xi_selected: Option<bool>,
    nfua_wm_active: bool,
    fs_prop_active: bool,

    // resizable() 128-entry LRU cache
    res_cache: [ResEntry; RES_CACHE_CAP],
    res_stamp: u64,

    // Snap Assist
    snap: SnapAssist,

    // Compositor switch & No invisible borders (v8 + v9)
    cm_on: Option<bool>,
    keep_until: f64,
    hint_stripped: bool,
}

impl Daemon {
    fn now_ms(&self) -> f64 {
        self.epoch.elapsed().as_secs_f64() * 1000.0
    }

    fn is_own_win(&self, w: Window) -> bool {
        w == self.strip || self.preview.owns_window(w)
    }

    fn has_atom(&self, w: Window, prop: Atom, want: Atom) -> bool {
        let Ok(c) = self.conn.get_property(false, w, prop, AtomEnum::ATOM, 0, 64) else {
            return false;
        };
        let Ok(rep) = c.reply() else {
            return false;
        };
        rep.value32()
            .map(|mut it| it.any(|a| a == want))
            .unwrap_or(false)
    }

    /// Read 4 CARDINALs, each clamped to `0..=0xFFFF` (X11 coordinates are 16-bit), so hostile
    /// or garbage property values can never overflow later `i32` geometry arithmetic.
    fn read_cardinals4(&self, w: Window, prop: Atom) -> Option<[i32; 4]> {
        let c = self
            .conn
            .get_property(false, w, prop, AtomEnum::CARDINAL, 0, 4)
            .ok()?;
        let rep = c.reply().ok()?;
        let mut it = rep.value32()?;
        let mut out = [0i32; 4];
        for slot in &mut out {
            *slot = clamp_card(it.next()?);
        }
        Some(out)
    }

    fn read_ext(&self, c: Window) -> [i32; 4] {
        self.read_cardinals4(c, self.atoms.gtk_ext)
            .unwrap_or([0; 4])
    }

    fn read_fe(&self, c: Window) -> [i32; 4] {
        self.read_cardinals4(c, self.atoms.net_fe)
            .unwrap_or([0; 4])
    }

    fn query_ptr(&mut self) -> Option<(i32, i32, Window, KeyButMask)> {
        let rep = self.conn.query_pointer(self.root).ok()?.reply().ok()?;
        self.ptr_known = rep.same_screen;
        self.ptr_x = i32::from(rep.root_x);
        self.ptr_y = i32::from(rep.root_y);
        if rep.same_screen {
            Some((self.ptr_x, self.ptr_y, rep.child, rep.mask))
        } else {
            None
        }
    }

    fn frame_geo(&self, f: Window) -> Option<Rect> {
        let rep = self.conn.get_geometry(f).ok()?.reply().ok()?;
        let bw = i32::from(rep.border_width);
        Some(Rect::new(
            i32::from(rep.x),
            i32::from(rep.y),
            i32::from(rep.width) + 2 * bw,
            i32::from(rep.height) + 2 * bw,
        ))
    }

    fn frame_of(&self, c: Window) -> Window {
        let mut w = c;
        let mut par = 0;
        for _ in 0..8 {
            let Ok(cookie) = self.conn.query_tree(w) else {
                par = 0;
                break;
            };
            let Ok(rep) = cookie.reply() else {
                par = 0;
                break;
            };
            par = rep.parent;
            if par == self.root || par == 0 {
                break;
            }
            w = par;
        }
        if par == self.root {
            w
        } else {
            0
        }
    }

    fn read_active(&self) -> Window {
        self.conn
            .get_property(
                false,
                self.root,
                self.atoms.active_window,
                AtomEnum::WINDOW,
                0,
                1,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut it| it.next()))
            .unwrap_or(0)
    }

    // ---- resizable(win) 128-entry LRU cache (Perf P0-2) ----

    fn res_drop(&mut self, w: Window) {
        if w == 0 {
            return;
        }
        for e in &mut self.res_cache {
            if e.win == w {
                e.win = 0;
                return;
            }
        }
    }

    fn resizable_uncached(&self, c: Window) -> bool {
        if !self.has_atom(c, self.atoms.allowed, self.atoms.resize) {
            return false;
        }
        if !self.normal_type(c) {
            return false;
        }
        if self.has_atom(c, self.atoms.state, self.atoms.full)
            || self.has_atom(c, self.atoms.state, self.atoms.hidden)
        {
            return false;
        }
        if self.has_atom(c, self.atoms.state, self.atoms.maxv)
            && self.has_atom(c, self.atoms.state, self.atoms.maxh)
        {
            return false;
        }
        // ICCCM WM_NORMAL_HINTS (WM_SIZE_HINTS): check PMinSize (1<<4) & PMaxSize (1<<5)
        if let Ok(cookie) = self.conn.get_property(
            false,
            c,
            AtomEnum::WM_NORMAL_HINTS,
            AtomEnum::WM_SIZE_HINTS,
            0,
            18,
        ) {
            if let Ok(rep) = cookie.reply() {
                if let Some(it) = rep.value32() {
                    let v: Vec<u32> = it.collect();
                    if v.len() >= 9 {
                        let flags = v[0];
                        let min_w = v[5] as i32;
                        let min_h = v[6] as i32;
                        let max_w = v[7] as i32;
                        let max_h = v[8] as i32;
                        const PMIN_MAX: u32 = (1 << 4) | (1 << 5);
                        if (flags & PMIN_MAX) == PMIN_MAX
                            && min_w > 0
                            && min_h > 0
                            && min_w == max_w
                            && min_h == max_h
                        {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    fn resizable(&mut self, c: Window) -> bool {
        for e in &mut self.res_cache {
            if e.win == c {
                self.res_stamp += 1;
                e.stamp = self.res_stamp;
                return e.val;
            }
        }
        let val = self.resizable_uncached(c);
        if self.debug > 1 {
            eprintln!("resizable miss 0x{:x} -> {}", c, i32::from(val));
        }
        if self.track_idx_by_client(c).is_some() {
            let mut slot = 0usize;
            for i in 0..RES_CACHE_CAP {
                if self.res_cache[i].win == 0 {
                    slot = i;
                    break;
                }
                if self.res_cache[i].stamp < self.res_cache[slot].stamp {
                    slot = i;
                }
            }
            self.res_stamp += 1;
            self.res_cache[slot] = ResEntry {
                win: c,
                val,
                stamp: self.res_stamp,
            };
        }
        val
    }

    fn normal_type(&self, c: Window) -> bool {
        let Ok(cookie) = self
            .conn
            .get_property(false, c, self.atoms.wtype, AtomEnum::ATOM, 0, 16)
        else {
            return true;
        };
        let Ok(rep) = cookie.reply() else {
            return true;
        };
        if let Some(first) = rep.value32().and_then(|mut it| it.next()) {
            first == self.atoms.normal || first == self.atoms.dialog || first == self.atoms.utility
        } else {
            true
        }
    }

    fn xfwm_framed(&self, c: Window) -> bool {
        self.read_fe(c) != [0, 0, 0, 0]
    }

    // ---- Root children cache (Wave A idle cost) ----

    fn kid_idx(&self, w: Window) -> Option<usize> {
        self.kids.iter().position(|k| k.win == w)
    }

    fn kid_add(&mut self, w: Window) -> usize {
        if let Some(i) = self.kid_idx(w) {
            return i;
        }
        self.kids.push(Kid {
            win: w,
            x: 0,
            y: 0,
            w: 0,
            h: 0,
            mapped: true,
            input_output: None,
            need: true,
            norect: true,
            serial: 0,
            seen: false,
        });
        self.kids.len() - 1
    }

    fn kid_drop(&mut self, w: Window) {
        if let Some(i) = self.kid_idx(w) {
            self.kids.swap_remove(i);
        }
    }

    fn kid_get(&mut self, w: Window) -> Option<usize> {
        if let Some(i) = self.kid_idx(w) {
            let k = self.kids[i];
            if !k.need && (k.input_output.is_some() || !k.mapped) {
                return Some(i);
            }
        }
        // Pipeline GetWindowAttributes + GetGeometry in a single round-trip
        let attr_cookie = self.conn.get_window_attributes(w).ok()?;
        let serial = attr_cookie.sequence_number();
        let geom_cookie = self.conn.get_geometry(w).ok()?;
        let (Ok(wa), Ok(geo)) = (attr_cookie.reply(), geom_cookie.reply()) else {
            self.kid_drop(w);
            return None;
        };
        let bw = i32::from(geo.border_width);
        let idx = self.kid_add(w);
        let k = &mut self.kids[idx];
        k.x = i32::from(geo.x);
        k.y = i32::from(geo.y);
        k.w = i32::from(geo.width) + 2 * bw;
        k.h = i32::from(geo.height) + 2 * bw;
        k.mapped = wa.map_state == MapState::VIEWABLE;
        k.input_output = Some(wa.class == WindowClass::INPUT_OUTPUT);
        k.need = false;
        k.norect = false;
        k.serial = serial;
        Some(idx)
    }

    fn near_ptr_kid(&self, k: &Kid) -> bool {
        if !self.ptr_known || k.norect {
            return true;
        }
        if !k.mapped {
            return false;
        }
        let m = self.sizes.outside_depth() + 2;
        Rect::new(k.x - m, k.y - m, k.w + 2 * m, k.h + 2 * m).contains(self.ptr_x, self.ptr_y)
    }

    // ---- Tracked clients ----

    fn track_idx_by_client(&self, client: Window) -> Option<usize> {
        if client == 0 {
            return None;
        }
        self.tracks.iter().position(|t| t.client == client)
    }

    fn track_idx_by_frame(&self, frame: Window) -> Option<usize> {
        if frame == 0 {
            return None;
        }
        self.tracks.iter().position(|t| t.frame == frame)
    }

    fn track_reparent(&mut self, w: Window, parent: Window) {
        let Some(ti) = self.track_idx_by_client(w) else {
            return;
        };
        let ki = if parent == self.root {
            self.kid_idx(w)
        } else {
            self.kid_idx(parent)
        };
        let new_frame = if parent == self.root {
            w
        } else if ki.is_some() {
            parent
        } else {
            0
        };
        self.tracks[ti].frame = new_frame;
        if new_frame == 0 {
            self.track_retry = true;
        } else if let Some(idx) = ki {
            let k = self.kids[idx];
            if !k.need {
                self.tracks[ti].x = k.x;
                self.tracks[ti].y = k.y;
                self.tracks[ti].w = k.w;
                self.tracks[ti].h = k.h;
            }
        }
    }

    fn track_add(&mut self, c: Window) -> bool {
        let f = self.frame_of(c);
        if f == 0 {
            return false;
        }
        let Some(g) = self.frame_geo(f) else {
            return false;
        };
        let ext = self.read_ext(c);
        let fe = self.read_fe(c);
        self.tracks.push(Track {
            client: c,
            frame: f,
            x: g.x,
            y: g.y,
            w: g.w,
            h: g.h,
            ext,
            pending: false,
            vis: Rect::default(),
            old_ext: [0; 4],
            check_ms: 0.0,
            quiet_until: 0.0,
            fe,
            have_fe: true,
        });
        true
    }

    fn tracks_sync(&mut self) {
        let cl: Vec<Window> = self
            .conn
            .get_property(
                false,
                self.root,
                self.atoms.client_list,
                AtomEnum::WINDOW,
                0,
                4096,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|it| it.collect()))
            .unwrap_or_default();

        // Drop clients that left
        let mut i = 0;
        while i < self.tracks.len() {
            let client = self.tracks[i].client;
            if cl.contains(&client) {
                i += 1;
            } else {
                self.res_drop(client);
                self.tracks.swap_remove(i);
            }
        }

        // Add new clients
        for &c in &cl {
            if self.track_idx_by_client(c).is_some() {
                continue;
            }
            let _ = self.conn.change_window_attributes(
                c,
                &x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                    .event_mask(EventMask::PROPERTY_CHANGE),
            );
            if !self.track_add(c) {
                self.track_retry = true;
            }
        }
        self.clist = cl;
    }

    fn rebuild(&mut self) {
        if self.track_retry {
            self.track_retry = false;
            let clist = self.clist.clone();
            for c in clist {
                if let Some(ti) = self.track_idx_by_client(c) {
                    if self.tracks[ti].frame == 0 {
                        self.tracks[ti].frame = self.frame_of(c);
                    }
                } else {
                    self.track_add(c);
                }
            }
        }
        self.frames.clear();
        self.stack.clear();
        self.others.clear();

        let tree_children = self
            .conn
            .query_tree(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.children);
        if let Some(children) = tree_children {
            for k in &mut self.kids {
                k.seen = false;
            }
            for win in children {
                if self.is_own_win(win) {
                    continue;
                }
                let Some(ki) = self.kid_get(win) else {
                    continue;
                };
                self.kids[ki].seen = true;
                let k = self.kids[ki];
                if !k.mapped || k.input_output != Some(true) {
                    continue;
                }
                let rect = Rect::new(k.x, k.y, k.w, k.h);
                self.others.push(rect);
                self.stack.push(win);
                if let Some(ti) = self.track_idx_by_frame(win) {
                    if !self.tracks[ti].have_fe {
                        let c = self.tracks[ti].client;
                        self.tracks[ti].fe = self.read_fe(c);
                        self.tracks[ti].have_fe = true;
                    }
                    let t = self.tracks[ti];
                    self.frames
                        .push(Frame::with_extents(win, t.client, rect, t.fe, t.ext));
                }
            }
            self.kids.retain(|k| k.seen);
        }
        self.dirty = false;
    }

    // ---- Strip management & press/drag handover ----

    fn hide(&mut self) {
        if self.shown {
            let _ = self.conn.unmap_window(self.strip);
            self.shown = false;
            self.cur_dir = None;
            let _ = self.conn.flush();
        }
    }

    fn send_root(&self, client: Window, msg_type: Atom, data: [u32; 5]) {
        let ev = ClientMessageEvent::new(32, client, msg_type, data);
        let _ = self.conn.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ev,
        );
    }

    fn sample(&mut self) {
        if self.gated == Some(true) {
            self.hide();
            return;
        }
        let Some((px, py, child, mask)) = self.query_ptr() else {
            self.hide();
            return;
        };
        if self.pend.is_some() {
            return;
        }
        if mask.intersects(KeyButMask::BUTTON1 | KeyButMask::BUTTON2 | KeyButMask::BUTTON3) {
            if !(self.shown && child == self.strip) {
                self.hide();
            }
            return;
        }
        if self.dirty {
            self.rebuild();
        }
        if self.debug > 1 {
            eprintln!(
                "sample {},{} frames={} stack={}",
                px,
                py,
                self.frames.len(),
                self.stack.len()
            );
        }

        // Top-down walk: first window containing point or whose zone contains point wins
        let nstack = self.stack.len();
        for i in (0..nstack).rev() {
            let o = self.others[i];
            let swin = self.stack[i];
            let f_opt = self.frames.iter().find(|fr| fr.frame == swin).copied();
            let over = o.contains(px, py);
            let hit = f_opt.and_then(|fr| zone_at(&fr, px, py, &self.sizes).map(|z| (fr, z)));
            let Some((f, (dir, piece))) = hit else {
                if over {
                    break;
                }
                continue;
            };
            if !self.resizable(f.client) {
                if self.debug > 1 {
                    eprintln!("  0x{:x} dir {} not resizable", f.client, dir.as_u32());
                }
                if over {
                    break;
                }
                continue;
            }
            if self.debug > 1 {
                eprintln!("  0x{:x} dir {}", f.client, dir.as_u32());
            }
            if !self.shown
                || self.cur_dir != Some(dir)
                || self.cur_frame != f.frame
                || self.cur_piece != piece
            {
                let _ = self.conn.configure_window(
                    self.strip,
                    &ConfigureWindowAux::new()
                        .x(piece.x)
                        .y(piece.y)
                        .width(piece.w.max(1) as u32)
                        .height(piece.h.max(1) as u32)
                        .sibling(f.frame)
                        .stack_mode(StackMode::ABOVE),
                );
                self.cursors.set(&self.conn, self.strip, dir.cursor_kind());
                if !self.shown {
                    let _ = self.conn.map_window(self.strip);
                }
                self.shown = true;
                self.cur_dir = Some(dir);
                self.cur_client = f.client;
                self.cur_frame = f.frame;
                self.cur_piece = piece;
                let _ = self.conn.flush();
            }
            return;
        }
        self.hide();
    }

    fn zone_press(&mut self, x: i32, y: i32, time: u32) {
        let dir_num = self.cur_dir.map(|d| d.as_u32() as i32).unwrap_or(-1);
        if self.debug > 0 {
            eprintln!(
                "press at {},{} dir {} client 0x{:x}",
                x, y, dir_num, self.cur_client
            );
        }
        let Some(dir) = self.cur_dir else {
            let _ = self.conn.ungrab_pointer(CURRENT_TIME);
            self.hide();
            return;
        };
        self.pend = Some(PendingPress {
            x,
            y,
            dir,
            client: self.cur_client,
        });
        // Source 2 = pager: raises and activates window without focus-stealing block
        self.send_root(self.cur_client, self.atoms.active_window, [2, time, 0, 0, 0]);
        let _ = self.conn.flush();
    }

    fn zone_release(&mut self) {
        if self.pend.take().is_some() && self.debug > 0 {
            eprintln!("click only (no drag), no resize");
        }
    }

    fn zone_lost(&mut self, why: &str) {
        if self.pend.take().is_some() && self.debug > 0 {
            eprintln!("pending zone press ended ({why}), no resize");
        }
    }

    fn start_resize(&mut self) {
        let Some(p) = self.pend.take() else {
            return;
        };
        let _ = self.conn.ungrab_pointer(CURRENT_TIME);
        self.hide();
        // Refresh WM server timestamp via dummy root PropertyNotify before _NET_WM_MOVERESIZE
        let one: [u8; 4] = 1u32.to_ne_bytes();
        let _ = self.conn.change_property(
            PropMode::REPLACE,
            self.root,
            self.atoms.touch,
            AtomEnum::CARDINAL,
            32,
            1,
            &one,
        );
        self.send_root(
            p.client,
            self.atoms.moveresize,
            [p.x as u32, p.y as u32, p.dir.as_u32(), 1, 1],
        );
        let _ = self.conn.flush();
        self.handed_client = p.client;
        if self.debug > 0 {
            eprintln!(
                "resize handed to the window manager, dir {} client 0x{:x}",
                p.dir.as_u32(),
                p.client
            );
        }
    }

    fn zone_motion(&mut self, x: i32, y: i32) {
        let Some(p) = self.pend else {
            return;
        };
        if (x - p.x).abs() < DRAG_START && (y - p.y).abs() < DRAG_START {
            return;
        }
        self.start_resize();
    }

    fn stuck_check(&mut self) {
        self.stuck_check_ms = 0.0;
        let client = self.handed_client;
        if client == 0 {
            return;
        }
        let Some((px, py, _, mask)) = self.query_ptr() else {
            return;
        };
        if mask.intersects(KeyButMask::BUTTON1 | KeyButMask::BUTTON2 | KeyButMask::BUTTON3) {
            return;
        }
        // RAII PointerGrabGuard: leak-proof probe to detect if WM still holds an orphaned grab
        if let Ok(Some(guard)) =
            PointerGrabGuard::acquire(&self.conn, self.root, false, EventMask::NO_EVENT)
        {
            guard.release();
            self.handed_client = 0;
            return;
        }
        if self.debug > 0 {
            eprintln!("window manager still resizing with no button down: cancel");
        }
        self.send_root(
            client,
            self.atoms.moveresize,
            [px as u32, py as u32, MOVERESIZE_CANCEL, 1, 1],
        );
        let _ = self.conn.flush();
        self.handed_client = 0;
    }

    // ---- Per-monitor workarea (v7) ----

    fn wa_refresh(&mut self) {
        let scr = &self.conn.setup().roots[self.screen_num];
        let sw = i32::from(scr.width_in_pixels);
        let sh = i32::from(scr.height_in_pixels);
        self.net_wa = self
            .read_cardinals4(self.root, self.atoms.workarea)
            .map(|v| Rect::new(v[0], v[1], v[2], v[3]))
            .filter(|r| r.w > 0 && r.h > 0)
            .unwrap_or(Rect::new(0, 0, sw, sh));
        self.wa_valid = true;
        self.mons.clear();
        self.mon_wa.clear();

        if self.rr_ok {
            if let Ok(cookie) = randr::get_monitors(&self.conn, self.root, true) {
                if let Ok(rep) = cookie.reply() {
                    for m in rep.monitors.iter().take(16) {
                        if m.width > 0 && m.height > 0 {
                            self.mons.push(Rect::new(
                                i32::from(m.x),
                                i32::from(m.y),
                                i32::from(m.width),
                                i32::from(m.height),
                            ));
                        }
                    }
                }
            }
        }
        if self.mons.len() <= 1 {
            return;
        }
        self.mon_wa = self.mons.clone();

        let cl: Vec<Window> = self
            .conn
            .get_property(
                false,
                self.root,
                self.atoms.client_list,
                AtomEnum::WINDOW,
                0,
                4096,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|it| it.collect()))
            .unwrap_or_default();

        for w in cl {
            let mut s = [0i32; 12];
            let mut have = false;
            if let Ok(c) = self.conn.get_property(
                false,
                w,
                self.atoms.strut_partial,
                AtomEnum::CARDINAL,
                0,
                12,
            ) {
                if let Ok(r) = c.reply() {
                    if let Some(it) = r.value32() {
                        let v: Vec<u32> = it.collect();
                        if v.len() >= 12 {
                            for (dst, &src) in s.iter_mut().zip(v.iter()) {
                                *dst = clamp_card(src);
                            }
                            have = true;
                        }
                    }
                }
            }
            if !have {
                if let Some(v) = self.read_cardinals4(w, self.atoms.strut) {
                    s[0..4].copy_from_slice(&v);
                    s[5] = sh - 1;
                    s[7] = sh - 1;
                    s[9] = sw - 1;
                    s[11] = sw - 1;
                    have = true;
                }
            }
            if !have || self.has_atom(w, self.atoms.state, self.atoms.hidden) {
                continue;
            }
            apply_strut_to_monitors(&mut self.mon_wa, sw, sh, s);
        }
    }

    fn workarea(&mut self, px: i32, py: i32) -> Rect {
        if !self.wa_valid {
            self.wa_refresh();
        }
        pick_monitor_workarea(px, py, &self.mons, &self.mon_wa, self.net_wa)
    }

    // ---- Vertical maximize & snap preview (v2 + v3 + v6 + v7) ----

    fn at_trigger(&mut self, edge: Dir, py: i32) -> bool {
        let wa = self.workarea(
            self.drag.fx + self.drag.fw / 2,
            self.drag.fy + self.drag.fh / 2,
        );
        match edge {
            Dir::Top => py <= wa.y + 1,
            Dir::Bottom => py >= wa.y + wa.h - 1,
            _ => false,
        }
    }

    fn set_vert(&self, client: Window, action: u32) {
        self.send_root(client, self.atoms.state, [action, self.atoms.maxv, 0, 1, 0]);
        let _ = self.conn.flush();
        if self.debug > 0 {
            eprintln!("vertical maximize {} on 0x{:x}", action, client);
        }
    }

    fn restore_height(&self, client: Window, frame_y: i32, frame_h: i32) {
        let fe = self.read_fe(client);
        let top = fe[2];
        let bottom = fe[3];
        let flags: u32 = 1 /* NorthWestGravity */ | (1 << 9) | (1 << 11) | (2 << 12);
        self.send_root(
            client,
            self.atoms.moveresize_window,
            [
                flags,
                0,
                frame_y as u32,
                0,
                (frame_h - top - bottom).max(1) as u32,
            ],
        );
        let _ = self.conn.sync();
    }

    fn raw_press(&mut self) {
        if self.gated == Some(true) {
            return;
        }
        self.drag.active = false;
        let Some((px, py, _, _)) = self.query_ptr() else {
            return;
        };
        if self.dirty {
            self.rebuild();
        }
        let hit = edge_at(
            px,
            py,
            &self.stack,
            &self.others,
            &self.frames,
            &self.sizes,
        )
        .map(|(e, f)| (e, *f));
        let Some((e, f)) = hit else {
            return;
        };
        if self.debug > 0 {
            eprintln!(
                "press {},{} near 0x{:x} frame {},{} {}x{} edge {}",
                px,
                py,
                f.client,
                f.x,
                f.y,
                f.w,
                f.h,
                e.as_u32()
            );
        }
        let ok = (self.shown && f.client == self.cur_client)
            || self.resizable(f.client)
            || self.has_atom(f.client, self.atoms.state, self.atoms.maxv);
        if !ok {
            return;
        }
        let Some(fg) = self.frame_geo(f.frame) else {
            return;
        };
        self.drag = DragState {
            active: true,
            edge: Some(e),
            client: f.client,
            frame: f.frame,
            px,
            py,
            fx: fg.x,
            fy: fg.y,
            fw: fg.w,
            fh: fg.h,
        };
        if self.debug > 0 {
            eprintln!(
                "edge press {} on 0x{:x}",
                if e == Dir::Top { "top" } else { "bottom" },
                f.client
            );
        }
    }

    fn drag_motion(&mut self) {
        if self.gated == Some(true) {
            self.drag_moved = false;
            self.preview.hide(&self.conn);
            return;
        }
        self.drag_moved = false;
        let Some((_, py, _, mask)) = self.query_ptr() else {
            return;
        };
        if !mask.contains(KeyButMask::BUTTON1) {
            return;
        }
        let Some(edge) = self.drag.edge else {
            return;
        };
        if (py - self.drag.py).abs() > 4 && self.at_trigger(edge, py) {
            if let Some(fg) = self.frame_geo(self.drag.frame) {
                let wa = self.workarea(
                    self.drag.fx + self.drag.fw / 2,
                    self.drag.fy + self.drag.fh / 2,
                );
                self.preview
                    .show(&self.conn, fg.x, wa.y, fg.w, wa.h, self.sizes.outline);
            }
        } else {
            self.preview.hide(&self.conn);
        }
    }

    fn raw_release(&mut self, time: u32) {
        if !self.drag.active {
            return;
        }
        self.drag.active = false;
        let was_preview = self.preview.is_shown();
        self.preview.hide(&self.conn);
        let Some((px, py, _, _)) = self.query_ptr() else {
            return;
        };
        // Let xfwm4 finish its resize first (matches C nanosleep 80ms)
        thread::sleep(Duration::from_millis(80));
        let Some(fg) = self.frame_geo(self.drag.frame) else {
            return;
        };
        let Some(edge) = self.drag.edge else {
            return;
        };
        let moved = (px - self.drag.px).abs() > 4 || (py - self.drag.py).abs() > 4;
        let trig = self.at_trigger(edge, py);
        if self.debug > 0 {
            eprintln!(
                "release {},{} (press {},{}) preview {} trigger {} frame y {}->{} h {}->{}",
                px,
                py,
                self.drag.px,
                self.drag.py,
                i32::from(was_preview),
                i32::from(trig),
                self.drag.fy,
                fg.y,
                self.drag.fh,
                fg.h
            );
        }
        if moved {
            let resized = is_vertical_resize_valid(edge, self.drag.fy, self.drag.fh, fg.y, fg.h);
            if (was_preview || trig) && resized {
                self.restore_height(self.drag.client, self.drag.fy, self.drag.fh);
                self.set_vert(self.drag.client, 1);
            }
            self.last_click.client = 0;
            return;
        }
        // Double-click on top/bottom edge toggles vertical maximize
        if self.last_click.client == self.drag.client
            && self.last_click.edge == Some(edge)
            && time.wrapping_sub(self.last_click.time) < 500
            && (px - self.last_click.x).abs() < 6
            && (py - self.last_click.y).abs() < 6
        {
            self.set_vert(self.drag.client, 2);
            self.last_click.client = 0;
            return;
        }
        self.last_click = LastClick {
            client: self.drag.client,
            edge: Some(edge),
            x: px,
            y: py,
            time,
        };
    }

    // ---- Fullscreen / monitor-covering gate (Perf P0-2) & nfua-wm pause ----

    fn set_root_event_mask(&self, paused: bool) {
        let mask = if paused {
            EventMask::PROPERTY_CHANGE
        } else {
            EventMask::SUBSTRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE
        };
        let _ = self.conn.change_window_attributes(
            self.root,
            &x11rb::protocol::xproto::ChangeWindowAttributesAux::new().event_mask(mask),
        );
    }

    fn read_fullscreen_active(&self) -> bool {
        let Ok(rep) = self
            .conn
            .get_property(
                false,
                self.root,
                self.atoms.fullscreen_active,
                AtomEnum::CARDINAL,
                0,
                1,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or(())
        else {
            return false;
        };
        rep.type_ == Atom::from(AtomEnum::CARDINAL)
            && rep.format == 32
            && rep.value32().and_then(|mut it| it.next()) == Some(1)
    }

    fn detect_nfua_wm(&self) -> bool {
        let Ok(root_rep) = self
            .conn
            .get_property(
                false,
                self.root,
                self.atoms.supporting_wm_check,
                AtomEnum::WINDOW,
                0,
                1,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or(())
        else {
            return false;
        };
        let Some(check_win) = root_rep.value32().and_then(|mut it| it.next()) else {
            return false;
        };
        if check_win == 0 {
            return false;
        }
        // Per EWMH, check_win must also carry _NET_SUPPORTING_WM_CHECK pointing to itself.
        let Ok(self_rep) = self
            .conn
            .get_property(
                false,
                check_win,
                self.atoms.supporting_wm_check,
                AtomEnum::WINDOW,
                0,
                1,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or(())
        else {
            return false;
        };
        if self_rep.value32().and_then(|mut it| it.next()) != Some(check_win) {
            return false;
        }
        let Ok(name_rep) = self
            .conn
            .get_property(
                false,
                check_win,
                self.atoms.wm_name,
                AtomEnum::ANY,
                0,
                64,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or(())
        else {
            return false;
        };
        if name_rep.format != 8
            || (name_rep.type_ != self.atoms.utf8_string
                && name_rep.type_ != Atom::from(AtomEnum::STRING))
        {
            return false;
        }
        is_nfua_wm_name(&name_rep.value)
    }

    fn set_xi_mask(&mut self, on: bool) {
        if self.xi_selected == Some(on) {
            return;
        }
        if self.xi_selected.is_none() && !on {
            self.xi_selected = Some(false);
            return;
        }
        let mask = if on {
            XIEventMask::RAW_MOTION
                | XIEventMask::RAW_BUTTON_PRESS
                | XIEventMask::RAW_BUTTON_RELEASE
        } else {
            XIEventMask::default()
        };
        let _ = xinput::xi_select_events(
            &self.conn,
            self.root,
            &[XiMaskStruct {
                deviceid: 1, // XIAllMasterDevices
                mask: vec![mask],
            }],
        );
        let _ = self.conn.flush();
        self.xi_selected = Some(on);
    }

    fn apply_gate(&mut self, want: bool, reason: &str) {
        if self.gated != Some(want) {
            let was = self.gated;
            self.gated = Some(want);
            if want {
                self.pending = false;
                self.drag_moved = false;
                self.drag.active = false;
                self.preview.hide(&self.conn);
                self.zone_lost(reason);
                self.hide();
                self.set_xi_mask(false);
                if self.debug > 0 {
                    eprintln!(
                        "{reason} gate on: 0x{:x}, raw motion unselected",
                        self.active_win
                    );
                }
            } else {
                self.set_xi_mask(true);
                if was == Some(true) {
                    self.dirty = true;
                    self.pending = true;
                }
                if self.debug > 0 {
                    eprintln!(
                        "{reason} gate off: 0x{:x}, raw motion selected",
                        self.active_win
                    );
                }
            }
        }
    }

    fn wm_check_update(&mut self) {
        let now = self.detect_nfua_wm();
        if now == self.nfua_wm_active {
            return;
        }
        self.nfua_wm_active = now;
        if now {
            self.snap.candidate = None;
            self.snap.check_ms = 0.0;
            self.stuck_check_ms = 0.0;
            self.keep_until = 0.0;
            self.hint_stripped = false;
            self.tracks.clear();
            self.kids.clear();
            self.frames.clear();
            self.clist.clear();
            self.set_root_event_mask(true);
            self.apply_gate(true, "nfua-wm");
            let _ = self.conn.flush();
        } else {
            self.set_root_event_mask(false);
            self.borders_apply();
            self.tracks_sync();
            self.wa_refresh();
            self.fs_prop_active = self.read_fullscreen_active();
            self.active_update();
            let _ = self.conn.flush();
        }
    }

    fn active_is_gated(&mut self) -> bool {
        if should_gate_active(self.nfua_wm_active, self.fs_prop_active, false) {
            return true;
        }
        let aw = self.active_win;
        if aw == 0 || aw == self.root || self.is_own_win(aw) {
            return false;
        }
        let Ok(attr_c) = self.conn.get_window_attributes(aw) else {
            return false;
        };
        let Ok(geom_c) = self.conn.get_geometry(aw) else {
            return false;
        };
        let (Ok(ca), Ok(cg)) = (attr_c.reply(), geom_c.reply()) else {
            return false;
        };
        if ca.map_state != MapState::VIEWABLE {
            return false;
        }
        if self.has_atom(aw, self.atoms.wtype, self.atoms.type_desktop)
            || self.has_atom(aw, self.atoms.wtype, self.atoms.type_dock)
        {
            return false;
        }
        if self.has_atom(aw, self.atoms.state, self.atoms.hidden) {
            return false;
        }
        if self.has_atom(aw, self.atoms.state, self.atoms.full) {
            return true;
        }

        let fg = if self.active_frame != 0 && self.active_frame != aw {
            match self.frame_geo(self.active_frame) {
                Some(r) => r,
                None => return false,
            }
        } else {
            let bw = i32::from(cg.border_width);
            Rect::new(
                i32::from(cg.x),
                i32::from(cg.y),
                i32::from(cg.width) + 2 * bw,
                i32::from(cg.height) + 2 * bw,
            )
        };

        let mut vis = fg;
        let (fe, ext) = if let Some(ti) = self.track_idx_by_client(aw) {
            if !self.tracks[ti].have_fe {
                self.tracks[ti].fe = self.read_fe(aw);
                self.tracks[ti].have_fe = true;
            }
            (self.tracks[ti].fe, self.tracks[ti].ext)
        } else if self.active_frame == 0 || self.active_frame == aw {
            ([0; 4], self.read_ext(aw))
        } else {
            ([0; 4], [0; 4])
        };

        if fe == [0, 0, 0, 0] {
            let tw = fg.w - ext[0] - ext[1];
            let th = fg.h - ext[2] - ext[3];
            if tw >= 1 && th >= 1 {
                vis = Rect::new(fg.x + ext[0], fg.y + ext[2], tw, th);
            }
        }

        if !self.wa_valid {
            self.wa_refresh();
        }
        if !self.mons.is_empty() {
            for m in &self.mons {
                if vis.x <= m.x
                    && vis.y <= m.y
                    && vis.x + vis.w >= m.x + m.w
                    && vis.y + vis.h >= m.y + m.h
                {
                    return true;
                }
            }
        } else {
            let scr = &self.conn.setup().roots[self.screen_num];
            let sw = i32::from(scr.width_in_pixels);
            let sh = i32::from(scr.height_in_pixels);
            if vis.x <= 0 && vis.y <= 0 && vis.x + vis.w >= sw && vis.y + vis.h >= sh {
                return true;
            }
        }
        false
    }

    fn active_update(&mut self) {
        if self.nfua_wm_active {
            self.apply_gate(true, "nfua-wm");
            return;
        }
        let prev = self.active_win;
        let w = self.read_active();
        if w != prev {
            self.res_drop(prev);
            self.res_drop(w);
            self.active_win = w;
            if w != 0
                && w != self.root
                && !self.is_own_win(w)
                && self.track_idx_by_client(w).is_none()
            {
                let _ = self.conn.change_window_attributes(
                    w,
                    &x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                        .event_mask(EventMask::PROPERTY_CHANGE),
                );
            }
        }
        if self.active_win != 0 && self.active_win != self.root && !self.is_own_win(self.active_win)
        {
            let f = self
                .track_idx_by_client(self.active_win)
                .map(|ti| self.tracks[ti].frame)
                .filter(|&f| f != 0)
                .unwrap_or_else(|| self.frame_of(self.active_win));
            self.active_frame = if f != 0 { f } else { self.active_win };
        } else {
            self.active_frame = 0;
        }

        let want = self.active_is_gated();
        self.apply_gate(want, "fullscreen");
    }

    // ---- Snap Assist (v5) ----

    fn keep_quiet(&self, frame: Window) -> bool {
        if let Some(ti) = self.track_idx_by_frame(frame) {
            let t = self.tracks[ti];
            t.pending || self.now_ms() < t.quiet_until
        } else {
            false
        }
    }

    fn snap_configure(&mut self, f: Window, r: Rect) {
        if !self.snap.enabled || f == self.strip {
            return;
        }
        let wa = self.workarea(r.x + r.w / 2, r.y + r.h / 2);
        let a = tile_area_in_workarea(r, wa);
        if self.keep_quiet(f) {
            self.snap.seen_area(f, a, true);
            return;
        }
        let was = self.snap.seen_area(f, a, true);
        if a.is_some() && a != was {
            self.snap.candidate = Some(f);
            self.snap.check_ms = self.now_ms() + 150.0;
        } else if self.snap.candidate == Some(f) && a.is_none() {
            self.snap.candidate = None;
            self.snap.check_ms = 0.0;
        }
    }

    fn snap_check(&mut self) {
        self.snap.check_ms = 0.0;
        let Some(f) = self.snap.candidate else {
            return;
        };
        if let Some((_, _, _, mask)) = self.query_ptr() {
            if mask.intersects(KeyButMask::BUTTON1 | KeyButMask::BUTTON2 | KeyButMask::BUTTON3) {
                self.snap.check_ms = self.now_ms() + 100.0;
                return;
            }
        }
        self.snap.candidate = None;
        let Some(r) = self.frame_geo(f) else {
            return;
        };
        let wa = self.workarea(r.x + r.w / 2, r.y + r.h / 2);
        let Some(a) = tile_area_in_workarea(r, wa) else {
            return;
        };
        if self.dirty {
            self.rebuild();
        }
        let Some(client) = self.frames.iter().find(|fr| fr.frame == f).map(|fr| fr.client) else {
            return;
        };
        let active = self.read_active();
        if client != active || self.has_atom(client, self.atoms.state, self.atoms.full) {
            return;
        }
        let line = format!(
            "snap {} {} {} {} {} {}\n",
            client,
            a.as_str(),
            wa.x,
            wa.y,
            wa.w,
            wa.h
        );
        if self.debug > 0 {
            eprint!("snap assist: {line}");
        }
        self.snap.send_line(&line, self.debug);
    }

    // ---- No invisible borders (v9) & Compositor-switch size keeping (v8) ----

    fn read_supported(&self) -> Option<Vec<Atom>> {
        let rep = self
            .conn
            .get_property(
                false,
                self.root,
                self.atoms.supported,
                AtomEnum::ATOM,
                0,
                4096,
            )
            .ok()?
            .reply()
            .ok()?;
        if rep.type_ != Atom::from(AtomEnum::ATOM) || rep.format != 32 {
            return None;
        }
        rep.value32().map(|it| it.collect())
    }

    fn borders_apply(&mut self) {
        let want = settings::no_invisible_borders_enabled();
        let Some(mut list) = self.read_supported() else {
            return;
        };
        let there = list.contains(&self.atoms.gtk_ext);
        if want && there {
            list.retain(|&a| a != self.atoms.gtk_ext);
            let mut bytes = Vec::with_capacity(list.len() * 4);
            for a in &list {
                bytes.extend_from_slice(&a.to_ne_bytes());
            }
            let _ = self.conn.change_property(
                PropMode::REPLACE,
                self.root,
                self.atoms.supported,
                AtomEnum::ATOM,
                32,
                list.len() as u32,
                &bytes,
            );
            self.hint_stripped = true;
            if self.debug > 0 {
                eprintln!("no invisible borders: _GTK_FRAME_EXTENTS taken out of _NET_SUPPORTED");
            }
        } else if !want && !there && self.hint_stripped {
            let bytes = self.atoms.gtk_ext.to_ne_bytes();
            let _ = self.conn.change_property(
                PropMode::APPEND,
                self.root,
                self.atoms.supported,
                AtomEnum::ATOM,
                32,
                1,
                &bytes,
            );
            self.hint_stripped = false;
            if self.debug > 0 {
                eprintln!("no invisible borders off: _GTK_FRAME_EXTENTS back in _NET_SUPPORTED");
            }
        }
        let _ = self.conn.flush();
    }

    fn borders_restore(&mut self) {
        if !self.hint_stripped {
            return;
        }
        if let Some(list) = self.read_supported() {
            if !list.contains(&self.atoms.gtk_ext) {
                let bytes = self.atoms.gtk_ext.to_ne_bytes();
                let _ = self.conn.change_property(
                    PropMode::APPEND,
                    self.root,
                    self.atoms.supported,
                    AtomEnum::ATOM,
                    32,
                    1,
                    &bytes,
                );
            }
        }
        self.hint_stripped = false;
        let _ = self.conn.sync();
    }

    fn cm_changed(&mut self, on: bool) {
        let was = self.cm_on;
        self.cm_on = Some(on);
        self.borders_apply();
        if was.is_none() || was == Some(on) {
            return;
        }
        if !settings::keep_enabled() {
            if self.debug > 0 {
                eprintln!(
                    "compositor {}: size keeping off",
                    if on { "on" } else { "off" }
                );
            }
            return;
        }
        let t = self.now_ms();
        self.keep_until = t + KEEP_WINDOW_MS;
        let mut count = 0usize;
        let n = self.tracks.len();
        for i in 0..n {
            self.tracks[i].pending = false;
            self.tracks[i].check_ms = 0.0;
            let client = self.tracks[i].client;
            if !self.normal_type(client)
                || self.xfwm_framed(client)
                || self.has_atom(client, self.atoms.state, self.atoms.full)
                || self.has_atom(client, self.atoms.state, self.atoms.maxv)
                || self.has_atom(client, self.atoms.state, self.atoms.maxh)
            {
                continue;
            }
            let k = &mut self.tracks[i];
            let vis = Rect::new(
                k.x + k.ext[0],
                k.y + k.ext[2],
                k.w - k.ext[0] - k.ext[1],
                k.h - k.ext[2] - k.ext[3],
            );
            if vis.w < 1 || vis.h < 1 {
                continue;
            }
            k.vis = vis;
            k.old_ext = k.ext;
            k.pending = true;
            count += 1;
        }
        if self.debug > 0 {
            eprintln!(
                "compositor {}: keeping the visible size of {} windows for {} ms",
                if on { "on" } else { "off" },
                count,
                KEEP_WINDOW_MS as i32
            );
        }
    }

    fn keep_touch(&mut self, ti: usize) {
        if self.tracks[ti].pending {
            self.tracks[ti].check_ms = self.now_ms() + KEEP_SETTLE_MS;
        }
    }

    fn keep_check(&mut self, ti: usize) {
        self.tracks[ti].check_ms = 0.0;
        if !self.tracks[ti].pending {
            return;
        }
        if self.now_ms() > self.keep_until {
            self.tracks[ti].pending = false;
            return;
        }
        let client = self.tracks[ti].client;
        let frame = self.tracks[ti].frame;
        let old_ext = self.tracks[ti].old_ext;
        let vis = self.tracks[ti].vis;
        let e = self.read_ext(client);
        if e == old_ext {
            return;
        }
        self.tracks[ti].pending = false;
        if self.has_atom(client, self.atoms.state, self.atoms.maxv)
            || self.has_atom(client, self.atoms.state, self.atoms.maxh)
            || self.has_atom(client, self.atoms.state, self.atoms.full)
        {
            return;
        }
        let Some(fg) = self.frame_geo(frame) else {
            return;
        };
        let tx = vis.x - e[0];
        let ty = vis.y - e[2];
        let tw = vis.w + e[0] + e[1];
        let th = vis.h + e[2] + e[3];
        if self.debug > 0 {
            eprintln!(
                "keep 0x{:x}: extents {},{},{},{} -> {},{},{},{}, frame {},{} {}x{} -> {},{} {}x{}",
                client,
                old_ext[0],
                old_ext[1],
                old_ext[2],
                old_ext[3],
                e[0],
                e[1],
                e[2],
                e[3],
                fg.x,
                fg.y,
                fg.w,
                fg.h,
                tx,
                ty,
                tw,
                th
            );
        }
        if tx == fg.x && ty == fg.y && tw == fg.w && th == fg.h {
            return;
        }
        self.tracks[ti].quiet_until = self.now_ms() + 1000.0;
        let flags: u32 = 1 /* NorthWestGravity */ | (0xf << 8) | (2 << 12);
        self.send_root(
            client,
            self.atoms.moveresize_window,
            [flags, tx as u32, ty as u32, tw as u32, th as u32],
        );
        let _ = self.conn.flush();
    }

    // ---- SubstructureNotify handler for Kid cache ----

    fn kid_event(&mut self, ev: &Event, serial: u64) -> bool {
        match ev {
            Event::CreateNotify(e) => {
                if e.parent != self.root {
                    return false;
                }
                let idx = self.kid_add(e.window);
                let bw = i32::from(e.border_width);
                let k = &mut self.kids[idx];
                k.x = i32::from(e.x);
                k.y = i32::from(e.y);
                k.w = i32::from(e.width) + 2 * bw;
                k.h = i32::from(e.height) + 2 * bw;
                k.mapped = false;
                k.input_output = None;
                k.need = false;
                k.norect = false;
                k.serial = serial;
                false
            }
            Event::DestroyNotify(e) => {
                if e.event != self.root {
                    return false;
                }
                let was = self
                    .kid_idx(e.window)
                    .map(|i| self.near_ptr_kid(&self.kids[i]))
                    .unwrap_or(true);
                self.kid_drop(e.window);
                was
            }
            Event::MapNotify(e) => {
                if e.event != self.root {
                    return false;
                }
                let Some(i) = self.kid_idx(e.window) else {
                    self.kid_add(e.window);
                    return true;
                };
                if serial >= self.kids[i].serial {
                    self.kids[i].mapped = true;
                }
                self.near_ptr_kid(&self.kids[i])
            }
            Event::UnmapNotify(e) => {
                if e.event != self.root {
                    return false;
                }
                let Some(i) = self.kid_idx(e.window) else {
                    self.kid_add(e.window);
                    return true;
                };
                let was = self.near_ptr_kid(&self.kids[i]);
                if serial >= self.kids[i].serial {
                    self.kids[i].mapped = false;
                }
                was
            }
            Event::ConfigureNotify(e) => {
                if e.event != self.root {
                    return false;
                }
                let existing = self.kid_idx(e.window);
                let was = existing
                    .map(|i| self.near_ptr_kid(&self.kids[i]))
                    .unwrap_or(true);
                let i = existing.unwrap_or_else(|| self.kid_add(e.window));
                if self.kids[i].serial == 0 || serial >= self.kids[i].serial {
                    let bw = i32::from(e.border_width);
                    let k = &mut self.kids[i];
                    k.x = i32::from(e.x);
                    k.y = i32::from(e.y);
                    k.w = i32::from(e.width) + 2 * bw;
                    k.h = i32::from(e.height) + 2 * bw;
                    k.norect = false;
                }
                was || self.near_ptr_kid(&self.kids[i])
            }
            Event::GravityNotify(e) => {
                if e.event != self.root {
                    return false;
                }
                let Some(i) = self.kid_idx(e.window) else {
                    self.kid_add(e.window);
                    return true;
                };
                let was = self.near_ptr_kid(&self.kids[i]);
                if serial >= self.kids[i].serial {
                    self.kids[i].x = i32::from(e.x);
                    self.kids[i].y = i32::from(e.y);
                }
                was || self.near_ptr_kid(&self.kids[i])
            }
            Event::CirculateNotify(e) => {
                if e.event != self.root {
                    return false;
                }
                self.kid_idx(e.window)
                    .map(|i| self.near_ptr_kid(&self.kids[i]))
                    .unwrap_or(true)
            }
            Event::ReparentNotify(e) => {
                if e.event != self.root {
                    return false;
                }
                self.track_reparent(e.window, e.parent);
                if e.parent == self.root {
                    let i = self.kid_add(e.window);
                    self.kids[i].need = true;
                    self.kids[i].mapped = true;
                    return true;
                }
                let was = self
                    .kid_idx(e.window)
                    .map(|i| self.near_ptr_kid(&self.kids[i]))
                    .unwrap_or(true);
                self.kid_drop(e.window);
                was
            }
            _ => false,
        }
    }

    // ---- Main event dispatch ----

    fn handle_event(&mut self, ev: Event, serial: u64) {
        if let Event::PropertyNotify(ref pn) = ev {
            if pn.window == self.root && pn.atom == self.atoms.supporting_wm_check {
                self.wm_check_update();
                return;
            }
        }
        if self.nfua_wm_active {
            return;
        }
        match ev {
            Event::XinputRawButtonPress(re) => {
                if re.detail == 1 {
                    self.raw_press();
                }
            }
            Event::XinputRawButtonRelease(re) => {
                if re.detail == 1 {
                    self.zone_lost("button up");
                    self.raw_release(re.time);
                    if self.handed_client != 0 {
                        self.stuck_check_ms = self.now_ms() + 40.0;
                    }
                }
            }
            Event::XinputRawMotion(_) => {
                if self.gated != Some(true) {
                    self.pending = true;
                    if self.drag.active {
                        self.drag_moved = true;
                    }
                }
            }
            Event::ButtonPress(bp) if bp.event == self.strip => {
                if bp.detail == 1 {
                    self.zone_press(i32::from(bp.root_x), i32::from(bp.root_y), bp.time);
                }
            }
            Event::ButtonRelease(br) if br.event == self.strip => {
                if br.detail == 1 {
                    self.zone_release();
                }
            }
            Event::MotionNotify(mn) if mn.event == self.strip => {
                self.zone_motion(i32::from(mn.root_x), i32::from(mn.root_y));
            }
            Event::LeaveNotify(ln) if ln.event == self.strip => {
                if ln.mode == NotifyMode::GRAB || ln.mode == NotifyMode::UNGRAB {
                    self.zone_lost("grab changed");
                }
            }
            Event::Expose(ex) => {
                self.preview.handle_expose(&self.conn, ex.window);
            }
            ref sub @ (Event::ConfigureNotify(_)
            | Event::MapNotify(_)
            | Event::UnmapNotify(_)
            | Event::CreateNotify(_)
            | Event::DestroyNotify(_)
            | Event::ReparentNotify(_)
            | Event::GravityNotify(_)
            | Event::CirculateNotify(_)) => {
                let w = match sub {
                    Event::ConfigureNotify(e) => e.window,
                    Event::MapNotify(e) => e.window,
                    Event::UnmapNotify(e) => e.window,
                    Event::CreateNotify(e) => e.window,
                    Event::DestroyNotify(e) => e.window,
                    Event::ReparentNotify(e) => e.window,
                    Event::GravityNotify(e) => e.window,
                    Event::CirculateNotify(e) => e.window,
                    _ => unreachable!(),
                };
                if w == self.strip {
                    return;
                }
                match sub {
                    Event::DestroyNotify(_) => {
                        self.res_drop(w);
                        if let Some(ti) = self.track_idx_by_frame(w) {
                            let c = self.tracks[ti].client;
                            self.res_drop(c);
                        }
                    }
                    Event::ReparentNotify(e) => {
                        if let Some(ti) = self.track_idx_by_client(e.window) {
                            let c = self.tracks[ti].client;
                            self.res_drop(c);
                        }
                    }
                    Event::ConfigureNotify(e) if e.event == self.root => {
                        let bw = i32::from(e.border_width);
                        let rect = Rect::new(
                            i32::from(e.x),
                            i32::from(e.y),
                            i32::from(e.width) + 2 * bw,
                            i32::from(e.height) + 2 * bw,
                        );
                        self.snap_configure(e.window, rect);
                        if let Some(ti) = self.track_idx_by_frame(e.window) {
                            self.tracks[ti].x = rect.x;
                            self.tracks[ti].y = rect.y;
                            self.tracks[ti].w = rect.w;
                            self.tracks[ti].h = rect.h;
                            self.keep_touch(ti);
                        }
                    }
                    _ => {}
                }
                let ours = self.preview.owns_window(w);
                let here = ours || self.kid_event(sub, serial);
                self.dirty = true;
                if self.gated != Some(true) && (here || self.shown) {
                    self.pending = true;
                }
                if self.mons.len() > 1 {
                    self.wa_valid = false;
                }
                let is_create = matches!(sub, Event::CreateNotify(_));
                if self.active_win != 0
                    && (w == self.active_win || w == self.active_frame)
                    && !is_create
                {
                    self.active_update();
                }
            }
            Event::PropertyNotify(pn) if pn.window == self.root => {
                if pn.atom == self.atoms.client_list {
                    self.dirty = true;
                    self.tracks_sync();
                    self.wa_valid = false;
                    self.active_update();
                } else if pn.atom == self.atoms.workarea {
                    self.wa_valid = false;
                } else if pn.atom == self.atoms.supported {
                    self.borders_apply();
                } else if pn.atom == self.atoms.active_window {
                    self.active_update();
                } else if pn.atom == self.atoms.fullscreen_active {
                    self.fs_prop_active = self.read_fullscreen_active();
                    self.active_update();
                }
            }
            Event::PropertyNotify(pn) => {
                let pa = pn.atom;
                let pw = pn.window;
                if pa == self.atoms.allowed
                    || pa == self.atoms.wtype
                    || pa == self.atoms.state
                    || pa == Atom::from(AtomEnum::WM_NORMAL_HINTS)
                    || pa == self.atoms.motif_hints
                {
                    self.res_drop(pw);
                    if self.gated != Some(true) && self.shown && pw == self.cur_client {
                        self.pending = true;
                    }
                }
                if pa == self.atoms.gtk_ext || pa == self.atoms.net_fe {
                    if let Some(ti) = self.track_idx_by_client(pw) {
                        if pa == self.atoms.gtk_ext {
                            self.tracks[ti].ext = self.read_ext(pw);
                            self.keep_touch(ti);
                        } else {
                            self.tracks[ti].fe = self.read_fe(pw);
                            self.tracks[ti].have_fe = true;
                        }
                        self.dirty = true;
                        let frame = self.tracks[ti].frame;
                        let near = if frame != 0 {
                            self.kid_idx(frame)
                                .map(|ki| self.near_ptr_kid(&self.kids[ki]))
                                .unwrap_or(true)
                        } else {
                            true
                        };
                        if self.gated != Some(true) && (self.shown || near) {
                            self.pending = true;
                        }
                    } else {
                        self.dirty = true;
                    }
                }
                if (pa == self.atoms.strut
                    || pa == self.atoms.strut_partial
                    || pa == self.atoms.state)
                    && self.mons.len() > 1
                {
                    self.wa_valid = false;
                }
                if pw == self.active_win
                    && (pa == self.atoms.state
                        || pa == self.atoms.wtype
                        || pa == self.atoms.gtk_ext
                        || pa == self.atoms.net_fe)
                {
                    self.active_update();
                }
            }
            Event::XfixesSelectionNotify(se) if self.xf_ok => {
                if se.selection == self.atoms.cm {
                    let on = se.subtype == SelectionEvent::SET_SELECTION_OWNER
                        && se.owner != x11rb::NONE;
                    self.cm_changed(on);
                }
            }
            Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) if self.rr_ok => {
                self.wa_valid = false;
                self.active_update();
            }
            _ => {}
        }
    }

    fn shutdown(&mut self) {
        self.borders_restore();
        self.cursors.release(&self.conn);
        self.preview.destroy(&self.conn);
        let _ = self.conn.destroy_window(self.strip);
        let _ = self.conn.sync();
    }
}

/// Entry point for the resident daemon (1:1 parity with `edge-grab.c` `main()`).
pub fn run_daemon() -> i32 {
    let debug = env::var("EDGE_GRAB_DEBUG")
        .ok()
        .and_then(|v| v.trim().parse::<i32>().ok())
        .unwrap_or(0);

    let mut scale_val = scale::shell_scale();
    let mut sizes = ZoneSizes::default();
    if scale_val > 0.0 {
        sizes = ZoneSizes::from_scale(scale_val);
        if debug > 0 {
            sizes.log_debug();
        }
    } else if debug > 0 {
        eprintln!("scale: no scale file, taken from the screen once the display is open");
    }

    // Bounded wait for X11 display (exits 75 / 0 on failure matching xwait.h)
    let (conn, screen_num) = xwait::start_connect(
        "edge-grab",
        "NFUA_EDGE_GRAB_DISPLAY_TRIES",
        "NFUA_EDGE_GRAB_DISPLAY_PAUSE",
    );
    let root = conn.setup().roots[screen_num].root;

    // Require XInput2 2.2
    let xi_ok = xinput::xi_query_version(&conn, 2, 2)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some();
    if !xi_ok {
        eprintln!("edge-grab: no XInput2");
        return 1;
    }

    let atoms = match Atoms::intern(&conn, screen_num) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("edge-grab: {e}");
            return 1;
        }
    };

    // RandR 1.5
    let rr_ok = randr::query_version(&conn, 1, 5)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.major_version > 1 || (r.major_version == 1 && r.minor_version >= 5))
        .unwrap_or(false);
    if rr_ok {
        let _ = randr::select_input(
            &conn,
            root,
            RrNotifyMask::SCREEN_CHANGE
                | RrNotifyMask::CRTC_CHANGE
                | RrNotifyMask::OUTPUT_CHANGE
                | RrNotifyMask::RESOURCE_CHANGE,
        );
    }

    if scale_val <= 0.0 {
        scale_val = scale::screen_scale(&conn, screen_num, root, rr_ok, debug);
        sizes = ZoneSizes::from_scale(scale_val);
        if debug > 0 {
            sizes.log_debug();
        }
    }
    sizes.apply_in_top_env();

    // Native HiDPI desktop-themed Xcursors via nfua_common_rs::xcursor::CursorManager
    let cursors = CursorManager::new(&conn, screen_num, sizes.scale as f32);

    // InputOnly override-redirect resize strip window
    let Ok(strip) = conn.generate_id() else {
        eprintln!("edge-grab: generate_id failed");
        return 1;
    };
    let strip_aux = CreateWindowAux::new()
        .override_redirect(1)
        .event_mask(
            EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::BUTTON_MOTION
                | EventMask::LEAVE_WINDOW,
        );
    if let Err(e) = conn.create_window(
        0,
        strip,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        x11rb::COPY_FROM_PARENT,
        &strip_aux,
    ) {
        eprintln!("edge-grab: create strip: {e}");
        return 1;
    }
    let _ = conn.change_property(
        PropMode::REPLACE,
        strip,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        8,
        b"edge-grab".len() as u32,
        b"edge-grab",
    );
    let cls = b"edge-grab\0edge-grab\0";
    let _ = conn.change_property(
        PropMode::REPLACE,
        strip,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        8,
        cls.len() as u32,
        cls,
    );

    // 4 SHM-backed snap preview outline strips
    let preview = match SnapPreview::create(&conn, screen_num) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("edge-grab: preview: {e}");
            return 1;
        }
    };

    let display_str = env::var("DISPLAY").unwrap_or_default();
    let snap = SnapAssist::new(&display_str);

    // XFixes compositor manager selection watch
    let xf_ok = xfixes::query_version(&conn, 5, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some();
    let mut cm_on = None;
    if xf_ok {
        let _ = xfixes::select_selection_input(
            &conn,
            root,
            atoms.cm,
            SelectionEventMask::SET_SELECTION_OWNER
                | SelectionEventMask::SELECTION_WINDOW_DESTROY
                | SelectionEventMask::SELECTION_CLIENT_CLOSE,
        );
        cm_on = conn
            .get_selection_owner(atoms.cm)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.owner != x11rb::NONE);
    } else {
        eprintln!("edge-grab: no XFixes, size keeping off");
    }

    let mut d = Daemon {
        conn,
        screen_num,
        root,
        atoms,
        strip,
        preview,
        cursors,
        sizes,
        debug,
        epoch: Instant::now(),
        rr_ok,
        xf_ok,
        frames: Vec::new(),
        others: Vec::new(),
        stack: Vec::new(),
        kids: Vec::new(),
        tracks: Vec::new(),
        clist: Vec::new(),
        track_retry: false,
        dirty: true,
        pending: false,
        ptr_known: false,
        ptr_x: 0,
        ptr_y: 0,
        shown: false,
        cur_dir: None,
        cur_client: 0,
        cur_frame: 0,
        cur_piece: Rect::default(),
        pend: None,
        handed_client: 0,
        stuck_check_ms: 0.0,
        drag: DragState::default(),
        drag_moved: false,
        last_click: LastClick::default(),
        wa_valid: false,
        net_wa: Rect::default(),
        mons: Vec::new(),
        mon_wa: Vec::new(),
        active_win: 0,
        active_frame: 0,
        gated: None,
        xi_selected: None,
        nfua_wm_active: false,
        fs_prop_active: false,
        res_cache: [ResEntry::default(); RES_CACHE_CAP],
        res_stamp: 0,
        snap,
        cm_on,
        keep_until: 0.0,
        hint_stripped: false,
    };

    // Subscribe to root property changes first so WM handovers during startup cannot be missed.
    d.set_root_event_mask(true);
    d.nfua_wm_active = d.detect_nfua_wm();
    if d.nfua_wm_active {
        d.apply_gate(true, "nfua-wm");
    } else {
        d.set_root_event_mask(false);
        d.borders_apply();
        d.tracks_sync();
        d.wa_refresh();
        d.fs_prop_active = d.read_fullscreen_active();
        d.active_update();
    }
    let _ = d.conn.flush();
    d.pending = false;

    let sigfd = SignalFd::new();
    let x11_fd = d.conn.stream().as_raw_fd();
    let mut last_sample_ms = 0.0f64;
    let mut exit_code = 0i32;

    'main: loop {
        // Drain all available X11 events
        loop {
            match d.conn.poll_for_event_with_sequence() {
                Ok(Some((ev, seq))) => d.handle_event(ev, seq),
                Ok(None) => break,
                Err(_) => {
                    // X server closed / IO error -> exit 1 cleanly (no panic, no core)
                    exit_code = 1;
                    break 'main;
                }
            }
        }

        let t = d.now_ms();
        if d.gated != Some(true) && d.pending && t - last_sample_ms >= 8.0 {
            d.sample();
            last_sample_ms = t;
            d.pending = false;
            if d.drag_moved && d.drag.active {
                d.drag_motion();
            }
        }
        if d.stuck_check_ms > 0.0 && t >= d.stuck_check_ms {
            d.stuck_check();
        }
        if d.snap.check_ms > 0.0 && t >= d.snap.check_ms {
            d.snap_check();
        }

        let mut keep_next_ms: Option<f64> = None;
        if d.keep_until > 0.0 {
            if t > d.keep_until {
                d.keep_until = 0.0;
                for tr in &mut d.tracks {
                    tr.pending = false;
                }
            }
            let n = d.tracks.len();
            for i in 0..n {
                let cm = d.tracks[i].check_ms;
                if cm > 0.0 {
                    if t >= cm {
                        d.keep_check(i);
                    } else if keep_next_ms.is_none_or(|cur| cm < cur) {
                        keep_next_ms = Some(cm);
                    }
                }
            }
        }

        if d.conn.flush().is_err() {
            exit_code = 1;
            break 'main;
        }

        // Compute exact next timer deadline (or infinite wait when completely idle)
        let mut wait_ms: Option<f64> = if d.gated != Some(true) && d.pending {
            Some((8.0 - (t - last_sample_ms)).max(0.0))
        } else {
            None
        };
        let mut fold_wait = |target: f64| {
            let rem = (target - t).max(0.0);
            wait_ms = Some(match wait_ms {
                Some(cur) => cur.min(rem),
                None => rem,
            });
        };
        if d.stuck_check_ms > 0.0 {
            fold_wait(d.stuck_check_ms);
        }
        if d.snap.check_ms > 0.0 {
            fold_wait(d.snap.check_ms);
        }
        if let Some(km) = keep_next_ms {
            fold_wait(km);
        }
        if d.keep_until > 0.0 {
            fold_wait(d.keep_until + 1.0);
        }

        // Timer handlers above (sample / stuck / snap / keep checks) do request-reply round
        // trips; x11rb may have read further events into its internal queue meanwhile. Those
        // never make the socket readable again, so poll() would sleep on them (lost wakeup).
        match d.conn.poll_for_event_with_sequence() {
            Ok(Some((ev, seq))) => {
                d.handle_event(ev, seq);
                continue 'main;
            }
            Ok(None) => {}
            Err(_) => {
                exit_code = 1;
                break 'main;
            }
        }

        let timeout_ms: libc::c_int = match wait_ms {
            None => -1,
            Some(w) => (w.ceil() as i32).clamp(0, 999),
        };

        let mut fds = [
            libc::pollfd {
                fd: x11_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sigfd.as_ref().map_or(-1, SignalFd::raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let nfds: libc::nfds_t = if sigfd.is_some() { 2 } else { 1 };
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), nfds, timeout_ms) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break 'main;
        }
        if nfds == 2 && (fds[1].revents & libc::POLLIN) != 0 {
            if let Some(ref s) = sigfd {
                if s.drain_signal() {
                    break 'main;
                }
            }
        }
        if (fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            // Drain any remaining events; next poll_for_event will observe EOF and exit 1
            if (fds[0].revents & libc::POLLIN) == 0 {
                exit_code = 1;
                break 'main;
            }
        }
    }

    if exit_code == 0 {
        d.shutdown();
    }
    exit_code
}

#[cfg(test)]
mod tests {
    use super::{clamp_card, is_nfua_wm_name, should_gate_active};

    #[test]
    fn test_clamp_card_bounds_hostile_cardinals() {
        assert_eq!(clamp_card(0), 0);
        assert_eq!(clamp_card(92), 92);
        assert_eq!(clamp_card(0xFFFF), 0xFFFF);
        assert_eq!(clamp_card(0x1_0000), 0xFFFF);
        assert_eq!(clamp_card(u32::MAX), 0xFFFF);
        // Worst-case frame arithmetic stays far from i32 overflow.
        let w = 0xFFFF + 2 * 0xFFFF;
        assert!(w - clamp_card(u32::MAX) - clamp_card(u32::MAX) > i32::MIN);
    }

    #[test]
    fn test_nfua_wm_detection_and_gate_predicates() {
        assert!(is_nfua_wm_name(b"nfua-wm"));
        assert!(is_nfua_wm_name(b"nfua-wm\0"));
        assert!(!is_nfua_wm_name(b"Xfwm4"));
        assert!(!is_nfua_wm_name(b"nfua-wm-other"));
        assert!(!is_nfua_wm_name(b""));

        // Any of nfua-wm active, _NFUA_FULLSCREEN_ACTIVE == 1, or EWMH fullscreen gates edge-grab.
        assert!(!should_gate_active(false, false, false));
        assert!(should_gate_active(true, false, false));
        assert!(should_gate_active(false, true, false));
        assert!(should_gate_active(false, false, true));
        assert!(should_gate_active(true, true, true));
    }
}
