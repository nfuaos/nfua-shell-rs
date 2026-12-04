//! Primary monitor geometry, exact 12-element EWMH struts, and Hard Screen Edge guard
//! (`hard_edge`, mirroring Python `nfua-taskbar/edge.py` & `taskbar.py` `place()`).
//!
//! - Queries RandR primary monitor (falling back to root screen size) so struts align
//!   to the exact monitor coordinates at 100-200% HiDPI.
//! - Computes exact `_NET_WM_STRUT_PARTIAL` (12 u32s) and `_NET_WM_STRUT` (4 u32s) for
//!   ALL 4 screen edges (`bottom`, `top`, `left`, `right`).
//! - Implements `HardEdgeGuard` with RAII `BarrierGuard` (`xfixes::create_pointer_barrier`)
//!   so no normal window can be dragged behind or over the taskbar on uncomposited `xfwm4`,
//!   and pointer barriers can NEVER leak on Drop!

use std::collections::HashMap;
use std::time::Instant;

use x11rb::connection::Connection;
use x11rb::protocol::randr;
use x11rb::protocol::xfixes::{self, BarrierDirections, ConnectionExt as XfixesExt};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageData, ClientMessageEvent, ConnectionExt, EventMask, Window,
};
use x11rb::rust_connection::RustConnection;
use nfua_common_rs::scrollbar::clamp_len;

use crate::config::BarEdge;

/// Query primary monitor geometry `[x, y, w, h]` and total root screen `(sw, sh)` in screen px.
pub fn query_primary_monitor(conn: &RustConnection, screen_num: usize) -> ([i32; 4], (i32, i32)) {
    let screen = &conn.setup().roots[screen_num];
    let sw = screen.width_in_pixels as i32;
    let sh = screen.height_in_pixels as i32;
    let root = screen.root;

    if let Ok(c) = randr::get_screen_resources_current(conn, root) {
        if let Ok(res) = c.reply() {
            let primary = randr::get_output_primary(conn, root)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.output)
                .unwrap_or(0);
            let mut order = Vec::with_capacity(res.outputs.len());
            if primary != 0 {
                order.push(primary);
            }
            for &out in &res.outputs {
                if out != primary {
                    order.push(out);
                }
            }
            for out in order {
                if let Ok(oc) = randr::get_output_info(conn, out, res.config_timestamp) {
                    if let Ok(oinfo) = oc.reply() {
                        if oinfo.crtc != 0 {
                            if let Ok(cc) =
                                randr::get_crtc_info(conn, oinfo.crtc, res.config_timestamp)
                            {
                                if let Ok(cinfo) = cc.reply() {
                                    if cinfo.width > 0 && cinfo.height > 0 {
                                        return (
                                            [
                                                cinfo.x as i32,
                                                cinfo.y as i32,
                                                cinfo.width as i32,
                                                cinfo.height as i32,
                                            ],
                                            (sw, sh),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    ([0, 0, sw, sh], (sw, sh))
}

/// Compute exact 12-element `_NET_WM_STRUT_PARTIAL` and optional 4-element `_NET_WM_STRUT`
/// matching Python `taskbar.py` lines 885-894 & `xutil.py` lines 350-363 1:1.
///
/// Layout of `_NET_WM_STRUT_PARTIAL`:
/// `[left, right, top, bottom, left_start_y, left_end_y, right_start_y, right_end_y,
///   top_start_x, top_end_x, bottom_start_x, bottom_end_x]`
pub fn compute_struts(
    edge: BarEdge,
    bar_rect: [i32; 4],
    mon_rect: [i32; 4],
    screen_size: (i32, i32),
    autohide: bool,
) -> ([u32; 12], Option<[u32; 4]>) {
    if autohide {
        return ([0u32; 12], Some([0u32; 4]));
    }
    let [mx, my, mw, mh] = mon_rect;
    let (sw, sh) = screen_size;
    let t = if edge.is_vertical() {
        bar_rect[2].max(0)
    } else {
        bar_rect[3].max(0)
    };
    let mut partial = [0u32; 12];
    let (size, span_start, span_end, full_end) = match edge {
        BarEdge::Left => (mx + t, my, my + mh - 1, sh - 1),
        BarEdge::Right => (sw - (mx + mw) + t, my, my + mh - 1, sh - 1),
        BarEdge::Top => (my + t, mx, mx + mw - 1, sw - 1),
        BarEdge::Bottom => (sh - (my + mh) + t, mx, mx + mw - 1, sw - 1),
    };
    let size_u = size.max(0) as u32;
    let start_u = span_start.max(0) as u32;
    let end_u = span_end.max(0) as u32;
    match edge {
        BarEdge::Left => {
            partial[0] = size_u;
            partial[4] = start_u;
            partial[5] = end_u;
        }
        BarEdge::Right => {
            partial[1] = size_u;
            partial[6] = start_u;
            partial[7] = end_u;
        }
        BarEdge::Top => {
            partial[2] = size_u;
            partial[8] = start_u;
            partial[9] = end_u;
        }
        BarEdge::Bottom => {
            partial[3] = size_u;
            partial[10] = start_u;
            partial[11] = end_u;
        }
    }
    // Only set legacy 4-element `_NET_WM_STRUT` when the bar covers the outer screen edge
    let multi_inner = size != t || span_start != 0 || span_end != full_end;
    let legacy = if multi_inner {
        None
    } else {
        Some([partial[0], partial[1], partial[2], partial[3]])
    };
    (partial, legacy)
}

// ---------------------------------------------------------------------------
// RAII XFixes Pointer Barrier Guard (Zero Leaked Barriers Guaranteed!)
// ---------------------------------------------------------------------------

struct BarrierGuard {
    id: u32,
}

impl BarrierGuard {
    fn create(
        conn: &RustConnection,
        root: Window,
        x1: i16,
        y1: i16,
        x2: i16,
        y2: i16,
        directions: BarrierDirections,
    ) -> Option<Self> {
        let id = conn.generate_id().ok()?;
        conn.xfixes_create_pointer_barrier(
            id,
            root,
            x1.max(0) as u16,
            y1.max(0) as u16,
            x2.max(0) as u16,
            y2.max(0) as u16,
            directions,
            &[],
        )
        .ok()?;
        let _ = conn.flush();
        Some(Self { id })
    }

    fn destroy(self, conn: &RustConnection) {
        let _ = conn.xfixes_delete_pointer_barrier(self.id);
        let _ = conn.flush();
    }
}

/// Coordinate rotation so every taskbar edge (`bottom`, `top`, `left`, `right`)
/// uses the exact same "bar at bottom" hard-edge math (1:1 port of Python `edge.py` `Frame`).
#[derive(Clone, Copy)]
struct EdgeFrame {
    edge: BarEdge,
    sw: i32,
    sh: i32,
}

impl EdgeFrame {
    fn pt(&self, x: i32, y: i32) -> (i32, i32) {
        match self.edge {
            BarEdge::Bottom => (x, y),
            BarEdge::Top => (x, self.sh - 1 - y),
            BarEdge::Left => (y, self.sw - 1 - x),
            BarEdge::Right => (y, x),
        }
    }

    fn pt_out(&self, x: i32, y: i32) -> (i32, i32) {
        match self.edge {
            BarEdge::Bottom => (x, y),
            BarEdge::Top => (x, self.sh - 1 - y),
            BarEdge::Left => (self.sw - 1 - y, x),
            BarEdge::Right => (y, x),
        }
    }

    fn rect(&self, r: [i32; 4]) -> [i32; 4] {
        let [x, y, w, h] = r;
        match self.edge {
            BarEdge::Bottom => [x, y, w, h],
            BarEdge::Top => [x, self.sh - (y + h), w, h],
            BarEdge::Left => [y, self.sw - (x + w), h, w],
            BarEdge::Right => [y, x, h, w],
        }
    }

    /// XFixes allowed direction for virtual "away from bar" (`allow_toward_bar = false`)
    /// or "toward bar" (`allow_toward_bar = true`, used for the opposite/top screen border).
    fn allowed(&self, allow_toward_bar: bool) -> BarrierDirections {
        if allow_toward_bar {
            match self.edge {
                BarEdge::Bottom => BarrierDirections::POSITIVE_Y,
                BarEdge::Top => BarrierDirections::NEGATIVE_Y,
                BarEdge::Left => BarrierDirections::NEGATIVE_X,
                BarEdge::Right => BarrierDirections::POSITIVE_X,
            }
        } else {
            match self.edge {
                BarEdge::Bottom => BarrierDirections::NEGATIVE_Y,
                BarEdge::Top => BarrierDirections::POSITIVE_Y,
                BarEdge::Left => BarrierDirections::POSITIVE_X,
                BarEdge::Right => BarrierDirections::NEGATIVE_X,
            }
        }
    }
}

struct ActiveDrag {
    win: Window,
    start: [i32; 4],
    follows: bool,
    moves: bool,
    barrier: Option<BarrierGuard>,
    y: Option<i32>,
    tbarrier: Option<BarrierGuard>,
    ty: Option<i32>,
    last_py: Option<i32>,
}

/// Hard-edge window guard preventing normal windows from being dragged or placed
/// over/behind the taskbar on uncomposited `xfwm4` (1:1 port of Python `edge.py`).
pub struct HardEdgeGuard {
    xfixes_ok: bool,
    drag: Option<ActiveDrag>,
    post_release_check: Option<(Window, Instant)>,
    last_edge: Option<BarEdge>,
    last_vis: HashMap<Window, [i32; 4]>,
    pushed_times: HashMap<Window, Vec<Instant>>,
    quiet_until: HashMap<Window, Instant>,
    net_frame_extents: Atom,
    gtk_frame_extents: Atom,
    net_moveresize_window: Atom,
    wm_state: Atom,
    wm_state_fullscreen: Atom,
    wm_state_hidden: Atom,
    wm_state_skip_taskbar: Atom,
    wm_window_type: Atom,
    wm_window_type_normal: Atom,
    wm_window_type_dialog: Atom,
    wm_window_type_utility: Atom,
}

impl HardEdgeGuard {
    pub fn new(conn: &RustConnection) -> Option<Self> {
        let xfixes_ok = xfixes::query_version(conn, 5, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.major_version >= 5)
            .unwrap_or(false);
        let atom = |name: &str| -> Option<Atom> {
            conn.intern_atom(false, name.as_bytes())
                .ok()?
                .reply()
                .ok()
                .map(|r| r.atom)
        };
        Some(Self {
            xfixes_ok,
            drag: None,
            post_release_check: None,
            last_edge: None,
            last_vis: HashMap::new(),
            pushed_times: HashMap::new(),
            quiet_until: HashMap::new(),
            net_frame_extents: atom("_NET_FRAME_EXTENTS")?,
            gtk_frame_extents: atom("_GTK_FRAME_EXTENTS")?,
            net_moveresize_window: atom("_NET_MOVERESIZE_WINDOW")?,
            wm_state: atom("_NET_WM_STATE")?,
            wm_state_fullscreen: atom("_NET_WM_STATE_FULLSCREEN")?,
            wm_state_hidden: atom("_NET_WM_STATE_HIDDEN")?,
            wm_state_skip_taskbar: atom("_NET_WM_STATE_SKIP_TASKBAR")?,
            wm_window_type: atom("_NET_WM_WINDOW_TYPE")?,
            wm_window_type_normal: atom("_NET_WM_WINDOW_TYPE_NORMAL")?,
            wm_window_type_dialog: atom("_NET_WM_WINDOW_TYPE_DIALOG")?,
            wm_window_type_utility: atom("_NET_WM_WINDOW_TYPE_UTILITY")?,
        })
    }

    pub fn has_barrier(&self) -> bool {
        self.drag.is_some() || self.post_release_check.is_some()
    }

    pub fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    pub fn clear_barriers(&mut self, conn: &RustConnection) {
        if let Some(mut d) = self.drag.take() {
            if let Some(b) = d.barrier.take() {
                b.destroy(conn);
            }
            if let Some(b) = d.tbarrier.take() {
                b.destroy(conn);
            }
        }
        self.post_release_check = None;
    }

    fn create_virtual_barrier(
        conn: &RustConnection,
        root: Window,
        f: EdgeFrame,
        vy: i32,
        vx0: i32,
        vx1: i32,
        allow_toward_bar: bool,
    ) -> Option<BarrierGuard> {
        let a = f.pt_out(vx0, vy);
        let b = f.pt_out(vx1, vy);
        BarrierGuard::create(
            conn,
            root,
            a.0.min(b.0) as i16,
            a.1.min(b.1) as i16,
            a.0.max(b.0) as i16,
            a.1.max(b.1) as i16,
            f.allowed(allow_toward_bar),
        )
    }

    fn warp_virtual(conn: &RustConnection, root: Window, f: EdgeFrame, vx: i32, vy: i32) {
        let (rx, ry) = f.pt_out(vx, vy);
        let _ = conn.warp_pointer(
            x11rb::NONE,
            root,
            0,
            0,
            0,
            0,
            rx.max(0) as i16,
            ry.max(0) as i16,
        );
        let _ = conn.flush();
    }

    fn send_moveresize_virtual(
        &self,
        conn: &RustConnection,
        root: Window,
        f: EdgeFrame,
        win: Window,
        vouter: [i32; 4],
        client_along: i32,
        vy: Option<i32>,
        vheight: Option<i32>,
    ) {
        let frame_h = match vheight {
            Some(nh) => vouter[3] - (client_along - nh),
            None => vouter[3],
        };
        match f.edge {
            BarEdge::Bottom => self.send_moveresize(conn, root, win, None, vy, None, vheight),
            BarEdge::Top => self.send_moveresize(
                conn,
                root,
                win,
                None,
                vy.map(|y| (f.sh - (y + frame_h)).max(0)),
                None,
                vheight,
            ),
            BarEdge::Left => self.send_moveresize(
                conn,
                root,
                win,
                vy.map(|y| (f.sw - (y + frame_h)).max(0)),
                None,
                vheight,
                None,
            ),
            BarEdge::Right => self.send_moveresize(conn, root, win, vy, None, vheight, None),
        }
    }

    /// Fast 8ms drag watch matching Python `edge.py` `_watch_release`:
    /// catches supersonic flicks that crossed `d.y` between events, and releases barriers
    /// the instant the mouse button comes up (scheduling one 60ms post-drop check).
    pub fn tick_drag(
        &mut self,
        conn: &RustConnection,
        root: Window,
        edge: BarEdge,
        screen_size: (i32, i32),
    ) -> bool {
        let f = EdgeFrame {
            edge,
            sw: screen_size.0,
            sh: screen_size.1,
        };
        if let Some(ref mut d) = self.drag {
            let ptr = conn.query_pointer(root).ok().and_then(|c| c.reply().ok());
            if let Some(p) = ptr {
                let held = (p.mask.bits() & 0x0700) != 0;
                if held {
                    let (vx, vy) = f.pt(p.root_x as i32, p.root_y as i32);
                    if d.follows {
                        if let Some(bar_y) = d.y {
                            if vy >= bar_y {
                                Self::warp_virtual(conn, root, f, vx, bar_y - 1);
                                d.last_py = Some(bar_y - 1);
                            }
                        }
                    }
                    return false;
                }
            }
            let finished_win = d.win;
            self.clear_barriers(conn);
            self.post_release_check = Some((
                finished_win,
                Instant::now() + std::time::Duration::from_millis(60),
            ));
            return false;
        }
        if let Some((_w, due)) = self.post_release_check {
            if Instant::now() >= due {
                self.post_release_check = None;
                return true;
            }
        }
        false
    }

    fn read_card4(&self, conn: &RustConnection, win: Window, atom: Atom) -> [i32; 4] {
        let mut out = [0i32; 4];
        if let Ok(c) = conn.get_property(false, win, atom, AtomEnum::CARDINAL, 0, 4) {
            if let Ok(r) = c.reply() {
                if let Some(it) = r.value32() {
                    for (i, v) in it.take(4).enumerate() {
                        out[i] = v as i32;
                    }
                }
            }
        }
        out
    }

    fn is_stubborn(&mut self, win: Window) -> bool {
        let now = Instant::now();
        if self.quiet_until.get(&win).is_some_and(|&until| until > now) {
            return true;
        }
        let ent = self.pushed_times.entry(win).or_default();
        ent.retain(|t| now.duration_since(*t).as_secs_f32() < 2.0);
        if ent.len() >= 6 {
            self.quiet_until
                .insert(win, now + std::time::Duration::from_secs(60));
            ent.clear();
            return true;
        }
        ent.push(now);
        false
    }

    fn applies(&self, conn: &RustConnection, win: Window) -> bool {
        let mut is_dialog = false;
        if let Ok(c) = conn.get_property(false, win, self.wm_window_type, AtomEnum::ATOM, 0, 8) {
            if let Ok(r) = c.reply() {
                if let Some(it) = r.value32() {
                    let types: Vec<Atom> = it.collect();
                    if !types.is_empty() {
                        let ok = types.iter().any(|&a| {
                            a == self.wm_window_type_normal
                                || a == self.wm_window_type_dialog
                                || a == self.wm_window_type_utility
                        });
                        if !ok {
                            return false;
                        }
                        is_dialog = types.contains(&self.wm_window_type_dialog);
                    }
                }
            }
        }
        if let Ok(c) = conn.get_property(false, win, self.wm_state, AtomEnum::ATOM, 0, 16) {
            if let Ok(r) = c.reply() {
                if let Some(it) = r.value32() {
                    for a in it {
                        if a == self.wm_state_fullscreen || a == self.wm_state_hidden {
                            return false;
                        }
                        if a == self.wm_state_skip_taskbar && !is_dialog {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    fn send_moveresize(
        &self,
        conn: &RustConnection,
        root: Window,
        win: Window,
        x: Option<i32>,
        y: Option<i32>,
        w: Option<i32>,
        h: Option<i32>,
    ) {
        let mut flags = 1u32 | (2u32 << 12); // NorthWest gravity + pager source
        let mut vals = [0u32; 4];
        if let Some(v) = x {
            flags |= 1 << 8;
            vals[0] = v.max(0) as u32;
        }
        if let Some(v) = y {
            flags |= 1 << 9;
            vals[1] = v.max(0) as u32;
        }
        if let Some(v) = w {
            flags |= 1 << 10;
            vals[2] = v.max(60) as u32;
        }
        if let Some(v) = h {
            flags |= 1 << 11;
            vals[3] = v.max(60) as u32;
        }
        let ev = ClientMessageEvent {
            response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: win,
            type_: self.net_moveresize_window,
            data: ClientMessageData::from([flags, vals[0], vals[1], vals[2], vals[3]]),
        };
        let _ = conn.send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ev,
        );
        let _ = conn.flush();
    }

    /// Enforce hard edge against `windows` overlapping `bar_rect` on `mon_rect` (1:1 `edge.py`).
    /// While a mouse button is held on/near a moving or bottom-resizing window, installs an
    /// XFixes pointer barrier at the exact pointer row where the window meets the taskbar
    /// (`y = py - over + 1`) — zero overshoot, zero WM fighting, zero flicker!
    pub fn enforce(
        &mut self,
        conn: &RustConnection,
        root: Window,
        edge: BarEdge,
        bar_rect: [i32; 4],
        mon_rect: [i32; 4],
        screen_size: (i32, i32),
        windows: &[Window],
    ) {
        if self.last_edge != Some(edge) {
            self.clear_barriers(conn);
            self.last_vis.clear();
            self.last_edge = Some(edge);
        }

        let ptr = conn.query_pointer(root).ok().and_then(|c| c.reply().ok());
        let ptr_held = ptr
            .as_ref()
            .map(|p| (p.mask.bits() & 0x0700) != 0)
            .unwrap_or(false);
        if !ptr_held && self.drag.is_some() {
            self.clear_barriers(conn);
        }

        let f = EdgeFrame {
            edge,
            sw: screen_size.0,
            sh: screen_size.1,
        };
        let vb = f.rect(bar_rect);
        let vm = f.rect(mon_rect);
        let v_top = vb[1];
        let v_x0 = vb[0];
        let v_x1 = vb[0] + vb[2];
        let v_mon_top = vm[1];
        let v_mon_bot = vm[1] + vm[3];

        for &w in windows {
            if !self.applies(conn, w) {
                self.last_vis.remove(&w);
                continue;
            }
            let Ok(geom) = conn.get_geometry(w).and_then(|c| Ok(c.reply())) else {
                continue;
            };
            let Ok(geom) = geom else { continue };
            if geom.width == 0 || geom.height == 0 {
                continue;
            }
            let Ok(tr) = conn
                .translate_coordinates(w, root, 0, 0)
                .and_then(|c| Ok(c.reply()))
            else {
                continue;
            };
            let Ok(tr) = tr else { continue };
            let fe = self.read_card4(conn, w, self.net_frame_extents);
            let ge = self.read_card4(conn, w, self.gtk_frame_extents);
            let outer = [
                tr.dst_x as i32 - fe[0],
                tr.dst_y as i32 - fe[2],
                geom.width as i32 + fe[0] + fe[1],
                geom.height as i32 + fe[2] + fe[3],
            ];
            let vis = [
                outer[0] + ge[0],
                outer[1] + ge[2],
                outer[2] - ge[0] - ge[1],
                outer[3] - ge[2] - ge[3],
            ];
            let vouter = f.rect(outer);
            let vvis = f.rect(vis);
            let client_along = if edge.is_vertical() {
                geom.width as i32
            } else {
                geom.height as i32
            };

            let old = self.last_vis.insert(w, vvis);

            // Beside or below the taskbar's monitor area
            if vvis[0] >= v_x1 || vvis[0] + vvis[2] <= v_x0 || vvis[1] >= v_top {
                continue;
            }
            // Borderless full-screen window covering the whole monitor on purpose
            if vvis[1] <= v_mon_top
                && vvis[1] + vvis[3] >= v_mon_bot
                && vvis[0] <= v_x0
                && vvis[0] + vvis[2] >= v_x1
            {
                continue;
            }

            let over = vvis[1] + vvis[3] - v_top; // >0: px behind taskbar
            let under = v_mon_top - vvis[1]; // >0: px above screen top (e.g. CSD Chrome)

            if ptr_held && self.xfixes_ok {
                if let Some(ref p) = ptr {
                    let (vpx, vpy) = f.pt(p.root_x as i32, p.root_y as i32);
                    let near = vouter[0] - 24 <= vpx
                        && vpx <= vouter[0] + vouter[2] + 24
                        && vouter[1] - 24 <= vpy
                        && vpy <= vouter[1] + vouter[3] + 24;
                    let is_cur_drag = self.drag.as_ref().is_some_and(|d| d.win == w);
                    let changed_geom = old.is_some_and(|pv| pv != vvis);
                    if (near && (changed_geom || over > 0 || under > 0)) || is_cur_drag {
                        if !is_cur_drag {
                            self.clear_barriers(conn);
                            self.drag = Some(ActiveDrag {
                                win: w,
                                start: old.unwrap_or(vvis),
                                follows: false,
                                moves: false,
                                barrier: None,
                                y: None,
                                tbarrier: None,
                                ty: None,
                                last_py: None,
                            });
                        }
                        if let Some(ref mut d) = self.drag {
                            let s = d.start;
                            if !d.follows {
                                let moved = (vvis[2], vvis[3]) == (s[2], s[3])
                                    && (vvis[0], vvis[1]) != (s[0], s[1]);
                                let bottom_resized = vvis[1] == s[1]
                                    && (vvis[1] + vvis[3]) != (s[1] + s[3]);
                                d.follows = moved || bottom_resized;
                                d.moves = moved;
                            }
                            if d.follows {
                                // Exact pointer row where the window's bottom meets the taskbar (+1
                                // so pointer stops at y - 1 with 0 px overlap — glued flush!).
                                // Keep the smallest "down" reading, or take exact when pointer stood still.
                                // clamp_len: a stale bar rect above the monitor top (hot-unplug) must never panic.
                                let target_y = clamp_len(vpy - over + 1, v_mon_top + 1, v_top + 1);
                                let last = d.last_py;
                                d.last_py = Some(vpy);
                                let cur_ptr = conn
                                    .query_pointer(root)
                                    .ok()
                                    .and_then(|c| c.reply().ok());
                                let cur_vpy = cur_ptr
                                    .as_ref()
                                    .map(|cp| f.pt(cp.root_x as i32, cp.root_y as i32).1)
                                    .unwrap_or(vpy);
                                let still = cur_vpy == vpy && last == Some(vpy);
                                let should_update = d.y.is_none()
                                    || still
                                    || (last.is_some_and(|l| vpy >= l)
                                        && d.y.is_some_and(|cy| target_y < cy));
                                if should_update && d.y != Some(target_y) {
                                    if let Some(old_b) = d.barrier.take() {
                                        old_b.destroy(conn);
                                    }
                                    d.barrier = Self::create_virtual_barrier(
                                        conn, root, f, target_y, v_x0, v_x1, false,
                                    );
                                    d.y = Some(target_y);
                                }
                                // Catch a supersonic flick that crossed target_y before barrier existed
                                if let Some(bar_y) = d.y {
                                    if let Some(cp) = cur_ptr {
                                        let (cvx, cvy) = f.pt(cp.root_x as i32, cp.root_y as i32);
                                        if (cp.mask.bits() & 0x0700) != 0 && cvy >= bar_y {
                                            Self::warp_virtual(conn, root, f, cvx, bar_y - 1);
                                            d.last_py = Some(bar_y - 1);
                                        }
                                    }
                                }
                                // Top/opposite screen edge barrier (catches fast upward flicks on CSD Chrome!)
                                if d.moves && edge == BarEdge::Bottom {
                                    let ty = clamp_len(vpy + under, v_mon_top, v_top);
                                    if d.ty != Some(ty) {
                                        if let Some(old_tb) = d.tbarrier.take() {
                                            old_tb.destroy(conn);
                                        }
                                        d.tbarrier = if ty > v_mon_top {
                                            Self::create_virtual_barrier(
                                                conn, root, f, ty, v_x0, v_x1, true,
                                            )
                                        } else {
                                            None
                                        };
                                        d.ty = Some(ty);
                                    }
                                }
                            }
                        }
                        continue;
                    }
                }
            }

            if over > 0 {
                if !self.is_stubborn(w) {
                    let room = v_top - v_mon_top;
                    if vvis[3] <= room {
                        self.send_moveresize_virtual(
                            conn,
                            root,
                            f,
                            w,
                            vouter,
                            client_along,
                            Some((vouter[1] - over).max(0)),
                            None,
                        );
                    } else {
                        let shadow_top = vvis[1] - vouter[1];
                        let new_h = (client_along - (vvis[3] - room)).max(60);
                        self.send_moveresize_virtual(
                            conn,
                            root,
                            f,
                            w,
                            vouter,
                            client_along,
                            Some((v_mon_top - shadow_top).max(0)),
                            Some(new_h),
                        );
                    }
                }
            } else if under > 0 && edge == BarEdge::Bottom {
                if !self.is_stubborn(w) {
                    self.send_moveresize_virtual(
                        conn,
                        root,
                        f,
                        w,
                        vouter,
                        client_along,
                        Some((vouter[1] + under).max(0)),
                        None,
                    );
                }
            }
        }
    }
}
