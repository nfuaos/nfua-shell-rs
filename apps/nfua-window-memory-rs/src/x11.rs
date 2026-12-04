//! Event-driven pure-Rust X11 window tracker (`x11rb` + `poll` + `pidfd_open`).
//!
//! Zero helper processes (`xdotool`/`xprop`), zero polling timers when idle, zero leaked X11
//! allocations, and 1:1 coordinate parity with `nfua-window-memory` under xfwm4 & X11 WMs.

use std::collections::{HashMap, HashSet};
use std::env;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::path::Path;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as RandrExt;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt, EventMask,
    MapState, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::geom::{self, Rect};
use crate::regex::Regex;
use crate::state::{self, Frame, Spot, StatePaths, PROG};

const QUIET: Duration = Duration::from_millis(200);
const MAX_WAIT: Duration = Duration::from_millis(500);

/// Error opening or communicating with the X display.
#[derive(Debug, Clone)]
pub struct XError(pub String);

impl std::fmt::Display for XError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Geometry read outcome for a tracked window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeomResult {
    /// Window no longer exists.
    Gone,
    /// Window is fullscreen, minimized/hidden, or maximized both ways — do not overwrite spot.
    Skip,
    /// Normal spot ready to compare/save.
    Spot(Spot),
}

struct Atoms {
    net_client_list: Atom,
    net_wm_pid: Atom,
    net_frame_extents: Atom,
    net_wm_state: Atom,
    net_wm_state_fullscreen: Atom,
    net_wm_state_hidden: Atom,
    net_wm_state_max_v: Atom,
    net_wm_state_max_h: Atom,
    net_wm_name: Atom,
}

impl Atoms {
    fn intern(conn: &RustConnection) -> Result<Self, XError> {
        let get = |name: &[u8]| -> Result<Atom, XError> {
            conn.intern_atom(false, name)
                .map_err(|e| XError(format!("X11 intern_atom failed: {e}")))?
                .reply()
                .map_err(|e| XError(format!("X11 intern_atom reply failed: {e}")))
                .map(|r| r.atom)
        };
        Ok(Self {
            net_client_list: get(b"_NET_CLIENT_LIST")?,
            net_wm_pid: get(b"_NET_WM_PID")?,
            net_frame_extents: get(b"_NET_FRAME_EXTENTS")?,
            net_wm_state: get(b"_NET_WM_STATE")?,
            net_wm_state_fullscreen: get(b"_NET_WM_STATE_FULLSCREEN")?,
            net_wm_state_hidden: get(b"_NET_WM_STATE_HIDDEN")?,
            net_wm_state_max_v: get(b"_NET_WM_STATE_MAXIMIZED_VERT")?,
            net_wm_state_max_h: get(b"_NET_WM_STATE_MAXIMIZED_HORZ")?,
            net_wm_name: get(b"_NET_WM_NAME")?,
        })
    }
}

/// RAII wrapper around a Linux `pidfd` file descriptor.
struct PidFd(RawFd);

impl PidFd {
    fn open(pid: u32) -> Option<Self> {
        // SAFETY: SYS_pidfd_open takes (pid_t, unsigned int flags).
        let fd = unsafe {
            libc::syscall(libc::SYS_pidfd_open, pid as libc::c_int, 0 as libc::c_uint) as RawFd
        };
        if fd >= 0 { Some(Self(fd)) } else { None }
    }

    fn as_raw(&self) -> RawFd {
        self.0
    }
}

impl Drop for PidFd {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an owned valid file descriptor opened by `PidFd::open`.
        unsafe {
            libc::close(self.0);
        }
    }
}

/// Single pure-Rust connection to the X11 server.
pub struct XConn {
    conn: RustConnection,
    screen_num: usize,
    pub root: Window,
    root_mask: EventMask,
    masks: HashMap<Window, EventMask>,
    atoms: Atoms,
}

impl XConn {
    pub fn connect() -> Result<Self, XError> {
        let disp = env::var("DISPLAY").unwrap_or_default();
        if disp.is_empty() {
            return Err(XError(
                "cannot open the X display (DISPLAY is not set)".to_string(),
            ));
        }
        let (conn, screen_num) = RustConnection::connect(None)
            .map_err(|_| XError(format!("cannot open the X display {disp}")))?;
        let root = conn.setup().roots[screen_num].root;
        let atoms = Atoms::intern(&conn)?;
        Ok(Self {
            conn,
            screen_num,
            root,
            root_mask: EventMask::NO_EVENT,
            masks: HashMap::new(),
            atoms,
        })
    }

    pub fn screen_size(&self) -> (i32, i32) {
        let s = &self.conn.setup().roots[self.screen_num];
        (i32::from(s.width_in_pixels), i32::from(s.height_in_pixels))
    }

    pub fn sync(&self) {
        let _ = self.conn.get_input_focus().and_then(|c| Ok(c.reply()));
    }

    pub fn flush(&self) {
        let _ = self.conn.flush();
    }

    pub fn select(&mut self, win: Window, mask: EventMask) {
        if win == self.root {
            self.root_mask = mask;
        }
        if mask == EventMask::NO_EVENT {
            self.masks.remove(&win);
        } else {
            self.masks.insert(win, mask);
        }
        let _ = self
            .conn
            .change_window_attributes(win, &ChangeWindowAttributesAux::new().event_mask(mask));
    }

    pub fn root_select(&mut self, mask: EventMask) {
        let combined = self.root_mask | mask;
        self.select(self.root, combined);
    }

    fn prop_u32_list(&self, win: Window, prop: Atom) -> Option<Vec<u32>> {
        let reply = self
            .conn
            .get_property(false, win, prop, AtomEnum::ANY, 0, 4096)
            .ok()?
            .reply()
            .ok()?;
        if reply.type_ == 0 || reply.format != 32 {
            return None;
        }
        let out: Vec<u32> = reply.value32()?.collect();
        Some(out)
    }

    fn prop_bytes(&self, win: Window, prop: Atom) -> Option<Vec<u8>> {
        let reply = self
            .conn
            .get_property(false, win, prop, AtomEnum::ANY, 0, 4096)
            .ok()?
            .reply()
            .ok()?;
        if reply.type_ == 0 || reply.format != 8 {
            return None;
        }
        Some(reply.value)
    }

    pub fn query_parent_and_children(&self, win: Window) -> Option<(Window, Vec<Window>)> {
        let tree = self.conn.query_tree(win).ok()?.reply().ok()?;
        Some((tree.parent, tree.children))
    }

    pub fn has_client_list(&self) -> bool {
        self.prop_u32_list(self.root, self.atoms.net_client_list)
            .is_some()
    }

    /// Client windows oldest first (`_NET_CLIENT_LIST`), or top-level/child windows with `WM_CLASS`.
    pub fn clients(&self) -> Vec<Window> {
        if let Some(list) = self.prop_u32_list(self.root, self.atoms.net_client_list) {
            return list;
        }
        let mut out = Vec::new();
        if let Some((_, kids)) = self.query_parent_and_children(self.root) {
            for w in kids {
                if self.wm_class_instance(w).is_some() {
                    out.push(w);
                } else if let Some((_, grandkids)) = self.query_parent_and_children(w) {
                    for c in grandkids {
                        if self.wm_class_instance(c).is_some() {
                            out.push(c);
                        }
                    }
                }
            }
        }
        out
    }

    /// Read `WM_CLASS` instance (`res_name`, bytes before first NUL), matching `XGetClassHint`.
    pub fn wm_class_instance(&self, win: Window) -> Option<String> {
        let bytes = self.prop_bytes(win, Atom::from(AtomEnum::WM_CLASS))?;
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        Some(String::from_utf8_lossy(&bytes[..end]).into_owned())
    }

    /// Read UTF-8 `_NET_WM_NAME` (falling back to `WM_NAME`), used for inspection helpers.
    #[allow(dead_code)]
    pub fn wm_title(&self, win: Window) -> Option<String> {
        if let Some(bytes) = self.prop_bytes(win, self.atoms.net_wm_name) {
            if !bytes.is_empty() {
                return Some(String::from_utf8_lossy(&bytes).into_owned());
            }
        }
        let bytes = self.prop_bytes(win, Atom::from(AtomEnum::WM_NAME))?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub fn pid(&self, win: Window) -> Option<u32> {
        let list = self.prop_u32_list(win, self.atoms.net_wm_pid)?;
        list.first().copied()
    }

    /// True while `win` still exists on the server.
    pub fn exists(&self, win: Window) -> bool {
        self.conn
            .get_window_attributes(win)
            .ok()
            .is_some_and(|c| c.reply().is_ok())
    }

    pub fn viewable(&self, win: Window) -> bool {
        self.conn
            .get_window_attributes(win)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|a| a.map_state == MapState::VIEWABLE)
            .unwrap_or(false)
    }

    /// Pipelined geometry + frame extents query (1 round-trip when top-level, 2 when reparented).
    /// Also returns `(reparented, has_extents)` so `record()` can wait once for `_NET_FRAME_EXTENTS`
    /// if a fast startup catches a freshly reparented window before the WM finishes setting extents.
    pub fn geometry_with_extents(&self, win: Window) -> (GeomResult, Frame, bool, bool) {
        let zero = Frame { left: 0, top: 0 };
        // Pipeline all four independent X11 requests before reading any reply.
        let Ok(c_geom) = self.conn.get_geometry(win) else {
            return (GeomResult::Gone, zero, false, false);
        };
        let c_state = self
            .conn
            .get_property(false, win, self.atoms.net_wm_state, AtomEnum::ANY, 0, 4096)
            .ok();
        let c_tree = self.conn.query_tree(win).ok();
        let c_ext = self
            .conn
            .get_property(
                false,
                win,
                self.atoms.net_frame_extents,
                AtomEnum::ANY,
                0,
                4096,
            )
            .ok();
        let _ = self.conn.flush();

        let Ok(geom) = c_geom.reply() else {
            return (GeomResult::Gone, zero, false, false);
        };
        if let Some(Ok(st_rep)) = c_state.map(|c| c.reply()) {
            if st_rep.type_ != 0 && st_rep.format == 32 {
                if let Some(vals) = st_rep.value32() {
                    let st: Vec<u32> = vals.collect();
                    let has = |a: Atom| st.contains(&a);
                    if has(self.atoms.net_wm_state_fullscreen)
                        || has(self.atoms.net_wm_state_hidden)
                        || (has(self.atoms.net_wm_state_max_v)
                            && has(self.atoms.net_wm_state_max_h))
                    {
                        return (GeomResult::Skip, zero, false, false);
                    }
                }
            }
        }
        let Ok(tree) = c_tree.ok_or(()).and_then(|c| c.reply().map_err(|_| ())) else {
            return (GeomResult::Gone, zero, false, false);
        };
        let ext_opt = c_ext
            .and_then(|c| c.reply().ok())
            .filter(|r| r.type_ != 0 && r.format == 32)
            .and_then(|r| {
                let vals: Vec<u32> = r.value32()?.collect();
                if vals.len() >= 4 {
                    // CARD32 from the WM: range-limit so `px - left` can never overflow.
                    Some((
                        state::clamp_frame(i64::from(vals[0])),
                        state::clamp_frame(i64::from(vals[2])),
                    ))
                } else {
                    None
                }
            });
        let has_extents = ext_opt.is_some();
        let (left, top) = ext_opt.unwrap_or((0, 0));

        let reparented = tree.parent != geom.root;
        let (px, py) = if !reparented {
            (i32::from(geom.x), i32::from(geom.y))
        } else {
            let Ok(Ok(tr)) = self
                .conn
                .translate_coordinates(win, geom.root, geom.x, geom.y)
                .map(|c| c.reply())
            else {
                return (GeomResult::Gone, zero, reparented, has_extents);
            };
            (i32::from(tr.dst_x), i32::from(tr.dst_y))
        };

        (
            GeomResult::Spot(Spot {
                x: px - left,
                y: py - top,
                w: i32::from(geom.width),
                h: i32::from(geom.height),
            }),
            Frame { left, top },
            reparented,
            has_extents,
        )
    }

    pub fn geometry(&self, win: Window) -> GeomResult {
        self.geometry_with_extents(win).0
    }

    /// Two-step resize then move (`XResizeWindow` + `XMoveWindow`), matching `place()`.
    pub fn move_resize(&self, win: Window, spot: Spot) {
        let w = spot.w.max(1) as u32;
        let h = spot.h.max(1) as u32;
        let _ = self
            .conn
            .configure_window(win, &ConfigureWindowAux::new().width(w).height(h));
        let _ = self
            .conn
            .configure_window(win, &ConfigureWindowAux::new().x(spot.x).y(spot.y));
        self.flush();
    }

    /// Single `XMoveResizeWindow` request used during pre-map catching.
    pub fn move_resize_single(&self, win: Window, spot: Spot) {
        let w = spot.w.max(1) as u32;
        let h = spot.h.max(1) as u32;
        let _ = self.conn.configure_window(
            win,
            &ConfigureWindowAux::new()
                .x(spot.x)
                .y(spot.y)
                .width(w)
                .height(h),
        );
        self.flush();
    }

    pub fn client_pos(&self, win: Window) -> Option<(i32, i32)> {
        let tr = self
            .conn
            .translate_coordinates(win, self.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        Some((i32::from(tr.dst_x), i32::from(tr.dst_y)))
    }

    /// Sleep in `poll()` until an X11 event arrives, `pidfd` becomes readable, or `timeout` elapses.
    /// `timeout == None` blocks indefinitely with zero timer wakeups.
    pub fn wait(
        &self,
        timeout: Option<Duration>,
        pidfd: Option<RawFd>,
    ) -> Result<(Vec<Event>, bool), XError> {
        self.flush();
        let mut out = Vec::new();
        while let Some(ev) = self
            .conn
            .poll_for_event()
            .map_err(|e| XError(format!("X11 connection error: {e}")))?
        {
            out.push(ev);
        }
        if !out.is_empty() {
            let pid_ready = pidfd.is_some_and(poll_fd_ready_now);
            return Ok((out, pid_ready));
        }

        let x_fd = self.conn.stream().as_raw_fd();
        let mut pfds = [
            libc::pollfd {
                fd: x_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: pidfd.unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let nfds: libc::nfds_t = if pidfd.is_some() { 2 } else { 1 };
        let ts = timeout.map(|d| libc::timespec {
            tv_sec: d.as_secs() as libc::time_t,
            tv_nsec: d.subsec_nanos() as libc::c_long,
        });
        let ts_ptr = ts
            .as_ref()
            .map_or(std::ptr::null(), |t| t as *const libc::timespec);

        // SAFETY: `pfds` is valid for `nfds` entries and `ts_ptr` is either null or valid.
        let rc = unsafe { libc::ppoll(pfds.as_mut_ptr(), nfds, ts_ptr, std::ptr::null()) };
        if rc <= 0 {
            return Ok((out, false));
        }
        let pid_ready = pidfd.is_some() && (pfds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0;
        if (pfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            while let Some(ev) = self
                .conn
                .poll_for_event()
                .map_err(|e| XError(format!("X11 connection error: {e}")))?
            {
                out.push(ev);
            }
        }
        Ok((out, pid_ready))
    }
}

fn poll_fd_ready_now(fd: RawFd) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` is a valid single pollfd.
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0
}

/// Point stdin/stdout of the forked background recorder at `/dev/null` so a caller that captured
/// its output (`$(nfua-window-memory track ... --fork)`) sees EOF as soon as the parent exits
/// instead of hanging until the tracked window closes. stderr stays (journal / launcher log).
fn detach_stdio() {
    // SAFETY: plain libc calls on a path literal and fds we own; failures are harmless.
    unsafe {
        let fd = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
        if fd >= 0 {
            libc::dup2(fd, libc::STDIN_FILENO);
            libc::dup2(fd, libc::STDOUT_FILENO);
            if fd > libc::STDERR_FILENO {
                libc::close(fd);
            }
        }
    }
}

/// Upper bound for `track --timeout` (one day): keeps `Duration`/`Instant` arithmetic panic-free
/// for absurd values like `1e300` while being far longer than any real app start-up.
pub const MAX_TRACK_TIMEOUT_SECS: f64 = 86_400.0;

/// Convert a user `--timeout` (seconds, any finite or non-finite `f64`) to a safe `Duration`.
pub fn track_timeout(secs: f64) -> Duration {
    if secs.is_nan() || secs <= 0.0 {
        return Duration::ZERO;
    }
    Duration::from_secs_f64(secs.min(MAX_TRACK_TIMEOUT_SECS))
}

/// One-shot screen size query via pure-Rust X11 (zero subprocesses).
pub fn query_screen_size() -> Option<(i32, i32)> {
    let x = XConn::connect().ok()?;
    Some(x.screen_size())
}

/// One-shot XRandR monitor list via pure-Rust `x11rb::protocol::randr` (zero subprocesses).
pub fn query_randr_monitors() -> Option<Vec<Rect>> {
    let (conn, screen_num) = RustConnection::connect(None).ok()?;
    let root = conn.setup().roots[screen_num].root;
    let rep = conn.randr_get_monitors(root, true).ok()?.reply().ok()?;
    let mut out = Vec::new();
    for m in rep.monitors {
        let w = i32::from(m.width);
        let h = i32::from(m.height);
        if w > 0 && h > 0 {
            let r = Rect {
                x: i32::from(m.x),
                y: i32::from(m.y),
                w,
                h,
            };
            if !out.contains(&r) {
                out.push(r);
            }
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Pre-map settlement: wait until WM reparents `win`; redo move if client landed off by frame.
///
/// Event-driven: `win` already has `STRUCTURE_NOTIFY` selected (see `premap_catch`), so the
/// `ReparentNotify` wakes the `ppoll` at once; there is no fixed-interval polling, even without a
/// window manager. Returns `false` if `win` was destroyed meanwhile (its `DestroyNotify` must not
/// be swallowed here, or the caller would wait out the whole `--timeout` for a dead window).
fn premap_settle(x: &mut XConn, win: Window, geo: Spot, frame: Frame, end: Instant) -> bool {
    loop {
        match x.query_parent_and_children(win) {
            None => return false,
            Some((parent, _)) if parent != x.root => break,
            Some(_) => {}
        }
        let now = Instant::now();
        if now >= end {
            break;
        }
        let Ok((events, _)) = x.wait(Some(end - now), None) else {
            return false;
        };
        if events
            .iter()
            .any(|ev| matches!(ev, Event::DestroyNotify(e) if e.window == win))
        {
            return false;
        }
    }
    x.sync();
    if x.client_pos(win) != Some((geo.x + frame.left, geo.y + frame.top)) {
        x.move_resize_single(win, geo);
    }
    true
}

/// Listen for newly created top-level windows matching `re` and move the first match before the
/// window manager maps it. Always deselects leftover pending windows on return.
fn premap_catch(
    x: &mut XConn,
    re: &Regex,
    geo: Spot,
    frame: Frame,
    timeout: Duration,
) -> Option<Window> {
    let mut pending: HashSet<Window> = HashSet::new();
    let end = Instant::now() + timeout;
    let mut caught: Option<Window> = None;

    'outer: while Instant::now() < end {
        let rem = end.saturating_duration_since(Instant::now());
        let step = rem.min(Duration::from_millis(500));
        let Ok((events, _)) = x.wait(Some(step), None) else {
            break;
        };
        for ev in events {
            let check_win = match ev {
                Event::CreateNotify(e) => {
                    if e.parent != x.root || e.override_redirect {
                        continue;
                    }
                    x.select(
                        e.window,
                        EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY,
                    );
                    pending.insert(e.window);
                    Some(e.window)
                }
                Event::PropertyNotify(e) if pending.contains(&e.window) => Some(e.window),
                Event::ReparentNotify(e) if pending.contains(&e.window) => {
                    pending.remove(&e.window);
                    if let Some(cls) = x.wm_class_instance(e.window) {
                        if re.is_match(&cls) {
                            x.move_resize_single(e.window, geo);
                            caught = Some(e.window);
                            break 'outer;
                        }
                    }
                    continue;
                }
                Event::DestroyNotify(e) => {
                    pending.remove(&e.window);
                    pending.remove(&e.event);
                    continue;
                }
                _ => continue,
            };

            if let Some(win) = check_win {
                if pending.contains(&win) {
                    if let Some(cls) = x.wm_class_instance(win) {
                        pending.remove(&win);
                        if re.is_match(&cls) {
                            x.move_resize_single(win, geo);
                            let settle_end = end.min(Instant::now() + Duration::from_secs(2));
                            if premap_settle(x, win, geo, frame, settle_end) {
                                caught = Some(win);
                                break 'outer;
                            }
                            // Destroyed before it was ever shown: keep listening for the next one.
                            x.select(win, EventMask::NO_EVENT);
                            continue;
                        }
                    }
                }
            }
        }
    }

    for w in pending {
        x.select(w, EventMask::NO_EVENT);
    }
    caught
}

/// Move and resize `win` to `geo`, re-checking up to 10×100ms in case the app adjusts itself right
/// after mapping.
pub fn place(x: &XConn, win: Window, geo: Spot) {
    x.move_resize(win, geo);
    for _ in 0..10 {
        std::thread::sleep(Duration::from_millis(100));
        match x.geometry(win) {
            GeomResult::Gone | GeomResult::Skip => return,
            GeomResult::Spot(now) if now == geo => return,
            GeomResult::Spot(_) => x.move_resize(win, geo),
        }
    }
}

/// Select `STRUCTURE_NOTIFY` on `win` and every ancestor frame up to `root`, deselecting all other
/// windows (including `root`).
fn watch(x: &mut XConn, win: Window) -> HashSet<Window> {
    let mut keep = vec![win];
    let mut cur = win;
    for _ in 0..8 {
        let Some((parent, _)) = x.query_parent_and_children(cur) else {
            break;
        };
        if parent == 0 || parent == x.root {
            break;
        }
        keep.push(parent);
        cur = parent;
    }
    let keep_set: HashSet<Window> = keep.iter().copied().collect();
    let others: Vec<Window> = x
        .masks
        .keys()
        .copied()
        .filter(|w| !keep_set.contains(w))
        .collect();
    for o in others {
        x.select(o, EventMask::NO_EVENT);
    }
    for w in keep {
        x.select(w, EventMask::STRUCTURE_NOTIFY);
    }
    keep_set
}

/// Event-driven recorder: sleeps in `ppoll()` with zero timers while idle; saves 200ms after the
/// last move/resize (at most every 500ms while moving); exits immediately on DestroyNotify.
fn record(x: &mut XConn, sp: &StatePaths, name: &str, win: Window, mut last: Option<Spot>) {
    let mut watched = watch(x, win);
    x.sync();
    // Trigger an immediate initial check (matching Python's due_since=now, last_ev=0.0).
    let mut due_since: Option<Instant> = Some(Instant::now());
    let mut last_ev: Option<Instant> = None;
    let mut awaiting_extents = false;

    loop {
        let timeout = if let Some(ds) = due_since {
            let now = Instant::now();
            let due = match last_ev {
                Some(le) => (le + QUIET).min(ds + MAX_WAIT),
                None => now,
            };
            if now >= due {
                due_since = None;
                let (res, frame, reparented, has_extents) = x.geometry_with_extents(win);
                match res {
                    GeomResult::Gone => return,
                    GeomResult::Skip => {}
                    GeomResult::Spot(cur) => {
                        if reparented && !has_extents && !awaiting_extents {
                            // Fast startup caught the window right after WM reparenting but before
                            // the WM set `_NET_FRAME_EXTENTS`; watch PropertyNotify once until it arrives.
                            x.select(win, EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE);
                            awaiting_extents = true;
                        } else if awaiting_extents && has_extents {
                            x.select(win, EventMask::STRUCTURE_NOTIFY);
                            awaiting_extents = false;
                        }
                        if last != Some(cur) {
                            if let Err(e) = state::save_spot(sp, name, cur, Some(frame)) {
                                // Logged once per distinct text; the next move retries the save.
                                state::log_error(sp, &format!("could not save spot {name:?}: {e}"));
                            }
                            last = Some(cur);
                        }
                    }
                }
                continue;
            }
            Some(due - now)
        } else {
            None
        };

        let Ok((events, _)) = x.wait(timeout, None) else {
            return;
        };
        for ev in events {
            if let Event::PropertyNotify(e) = &ev {
                if awaiting_extents
                    && e.window == win
                    && e.atom == x.atoms.net_frame_extents
                {
                    let now = Instant::now();
                    if due_since.is_none() {
                        due_since = Some(now);
                    }
                    last_ev = Some(now);
                }
                continue;
            }
            let (evwin, about, is_destroy, is_reparent) = match ev {
                Event::DestroyNotify(e) => (e.event, e.window, true, false),
                Event::ReparentNotify(e) => (e.event, e.window, false, true),
                Event::ConfigureNotify(e) => (e.event, e.window, false, false),
                Event::MapNotify(e) => (e.event, e.window, false, false),
                Event::UnmapNotify(e) => (e.event, e.window, false, false),
                _ => continue,
            };
            if !watched.contains(&evwin) {
                continue;
            }
            if is_destroy && about == win {
                return;
            }
            if is_reparent && about == win {
                watched = watch(x, win);
                awaiting_extents = false;
            }
            let now = Instant::now();
            if due_since.is_none() {
                due_since = Some(now);
            }
            last_ev = Some(now);
        }
    }
}

/// Options for `nfua-window-memory track`.
pub struct TrackOpts {
    pub name: String,
    pub pid: Option<u32>,
    pub class_regex: Option<String>,
    pub restore: bool,
    pub timeout_secs: f64,
    pub fork: bool,
}

/// Run `track`: wait for matching window, optionally restore spot, then record moves/resizes until closed.
pub fn track(sp: &StatePaths, opts: TrackOpts) -> i32 {
    let pat = match opts.class_regex.as_deref() {
        Some(raw) => match Regex::new(raw) {
            Ok(r) => Some(r),
            Err(e) => {
                eprintln!("{PROG}: invalid --class regex {raw:?}: {e}");
                return 2;
            }
        },
        None => None,
    };

    let geo = if opts.restore {
        geom::load_spot(sp, &opts.name)
    } else {
        None
    };

    let mut x = match XConn::connect() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{PROG}: {}, so windows are neither put back nor remembered.", e.0);
            state::log_error(sp, &e.0);
            return 1;
        }
    };

    let use_premap = pat.is_some() && geo.is_some();
    if use_premap {
        x.root_select(EventMask::SUBSTRUCTURE_NOTIFY);
        x.sync();
    }

    let root_wait_mask = if x.has_client_list() {
        EventMask::PROPERTY_CHANGE
    } else {
        EventMask::SUBSTRUCTURE_NOTIFY
    };
    x.root_select(root_wait_mask);

    let mut known: HashMap<Window, bool> = HashMap::new();
    let check_ours = |x: &XConn, known: &HashMap<Window, bool>, w: Window| -> bool {
        if let Some(&hit) = known.get(&w) {
            return hit;
        }
        if let Some(ref re) = pat {
            x.wm_class_instance(w).is_some_and(|c| re.is_match(&c))
        } else if let Some(p) = opts.pid {
            x.pid(w) == Some(p)
        } else {
            false
        }
    };

    // Snapshot every window open before launch (including minimized/unmapped ones) so
    // un-minimizing an older window is never mistaken for the new one.
    let before: HashSet<Window> = if pat.is_some() {
        x.clients()
            .into_iter()
            .filter(|&w| check_ours(&x, &known, w))
            .collect()
    } else {
        HashSet::new()
    };

    if opts.fork {
        x.sync();
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        // SAFETY: Process is strictly single-threaded here; parent exits immediately via `_exit(0)`
        // without running destructors or closing the shared X11 socket.
        let pid = unsafe { libc::fork() };
        if pid > 0 {
            unsafe { libc::_exit(0) };
        }
        if pid < 0 {
            state::log_error(sp, "fork() failed; continuing in foreground");
        } else {
            detach_stdio();
        }
    }

    let pidfd = opts.pid.and_then(PidFd::open);

    let find_newest = |x: &mut XConn, known: &mut HashMap<Window, bool>| -> Option<Window> {
        let mut found = None;
        for w in x.clients() {
            if before.contains(&w) || !check_ours(x, known, w) {
                continue;
            }
            if x.viewable(w) {
                known.insert(w, true);
                found = Some(w);
            } else if !x.masks.contains_key(&w) {
                x.select(w, EventMask::STRUCTURE_NOTIFY);
            }
        }
        found
    };

    let timeout = track_timeout(opts.timeout_secs);
    let end = Instant::now() + timeout;
    let mut win: Option<Window> = None;

    if use_premap {
        if let (Some(ref re), Some(g)) = (&pat, geo) {
            let frame = state::load_frame(sp, &opts.name).unwrap_or(Frame { left: 0, top: 0 });
            if let Some(caught) = premap_catch(&mut x, re, g, frame, timeout) {
                x.select(caught, EventMask::STRUCTURE_NOTIFY);
                let mut chosen = Some(caught);
                while let Some(c) = chosen {
                    if Instant::now() >= end || x.viewable(c) {
                        break;
                    }
                    if let Some(new_w) = find_newest(&mut x, &mut known) {
                        chosen = Some(new_w);
                        break;
                    }
                    if !x.exists(c) {
                        // The caught window died unshown: fall through to the normal wait for a
                        // newer matching window instead of recording a dead one.
                        chosen = None;
                        break;
                    }
                    let rem = end.saturating_duration_since(Instant::now());
                    let _ = x.wait(Some(rem.min(Duration::from_secs(1))), None);
                }
                win = chosen;
            }
        }
    }

    while win.is_none() && Instant::now() < end {
        if let Some(p) = opts.pid {
            if !Path::new(&format!("/proc/{p}")).exists() {
                return 0;
            }
        }
        if let Some(found) = find_newest(&mut x, &mut known) {
            win = Some(found);
            break;
        }
        let rem = end.saturating_duration_since(Instant::now());
        let step = rem.min(Duration::from_secs(1));
        match x.wait(Some(step), pidfd.as_ref().map(PidFd::as_raw)) {
            Ok((_, true)) => return 0,
            Ok((_, false)) => {}
            Err(_) => return 0,
        }
    }

    drop(pidfd);

    let Some(target_win) = win else {
        return 0;
    };

    let mut last: Option<Spot> = None;
    if let Some(g) = geo {
        place(&x, target_win, g);
        if let GeomResult::Spot(cur) = x.geometry(target_win) {
            last = Some(cur);
        }
    }
    record(&mut x, sp, &opts.name, target_win, last);
    0
}

/// Target selector for one-shot `--save` / `--restore` commands.
pub enum WindowSelector {
    Win(Window),
    Pid(u32),
    Class(String),
}

fn find_window(x: &XConn, sel: &WindowSelector) -> Result<Option<Window>, String> {
    match sel {
        WindowSelector::Win(w) => Ok(Some(*w)),
        WindowSelector::Pid(p) => {
            let mut found = None;
            for w in x.clients() {
                if x.pid(w) == Some(*p) {
                    found = Some(w);
                }
            }
            Ok(found)
        }
        WindowSelector::Class(raw) => {
            let re = Regex::new(raw)?;
            let mut found = None;
            for w in x.clients() {
                if x.wm_class_instance(w).is_some_and(|c| re.is_match(&c)) {
                    found = Some(w);
                }
            }
            Ok(found)
        }
    }
}

/// One-shot save of a live X11 window's geometry under `name`.
pub fn save_live_window(sp: &StatePaths, name: &str, sel: &WindowSelector) -> i32 {
    let x = match XConn::connect() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{PROG}: {}", e.0);
            state::log_error(sp, &e.0);
            return 1;
        }
    };
    let win = match find_window(&x, sel) {
        Ok(Some(w)) => w,
        Ok(None) => {
            eprintln!("{PROG}: no matching window found");
            return 1;
        }
        Err(e) => {
            eprintln!("{PROG}: invalid regex: {e}");
            return 2;
        }
    };
    let (res, frame, _, _) = x.geometry_with_extents(win);
    match res {
        GeomResult::Spot(spot) => match state::save_spot(sp, name, spot, Some(frame)) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{PROG}: failed to save spot: {e}");
                1
            }
        },
        GeomResult::Skip => {
            eprintln!("{PROG}: window is maximized, fullscreen, or minimized; not saved");
            1
        }
        GeomResult::Gone => {
            eprintln!("{PROG}: window not found");
            1
        }
    }
}

/// One-shot restore of a saved spot onto a live X11 window.
pub fn restore_live_window(sp: &StatePaths, name: &str, sel: &WindowSelector) -> i32 {
    let Some(geo) = geom::load_spot(sp, name) else {
        eprintln!("{PROG}: no saved spot for {name:?}");
        return 1;
    };
    let x = match XConn::connect() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{PROG}: {}", e.0);
            state::log_error(sp, &e.0);
            return 1;
        }
    };
    let win = match find_window(&x, sel) {
        Ok(Some(w)) => w,
        Ok(None) => {
            eprintln!("{PROG}: no matching window found");
            return 1;
        }
        Err(e) => {
            eprintln!("{PROG}: invalid regex: {e}");
            return 2;
        }
    };
    place(&x, win, geo);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_track_timeout_is_panic_free() {
        assert_eq!(track_timeout(30.0), Duration::from_secs(30));
        assert_eq!(track_timeout(0.0), Duration::ZERO);
        assert_eq!(track_timeout(-5.0), Duration::ZERO);
        assert_eq!(track_timeout(f64::NAN), Duration::ZERO);
        assert_eq!(track_timeout(f64::NEG_INFINITY), Duration::ZERO);
        let cap = Duration::from_secs_f64(MAX_TRACK_TIMEOUT_SECS);
        assert_eq!(track_timeout(1e300), cap);
        assert_eq!(track_timeout(f64::INFINITY), cap);
        // The resulting deadline arithmetic must not overflow either.
        let _ = Instant::now() + track_timeout(f64::MAX);
    }

    #[test]
    fn test_connect_without_display_is_an_error_not_a_panic() {
        // Only checks the DISPLAY-unset branch through a child env, never a real display.
        if std::env::var_os("DISPLAY").is_none() {
            assert!(XConn::connect().is_err());
        }
    }
}
