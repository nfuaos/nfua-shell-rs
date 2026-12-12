//! Native X11 layer for `nfua-cad-rs` (`x11rb`):
//! - RAII `CadGrabGuard` (keyboard + pointer grabs, compile-time impossible to leak); when
//!   another client already holds the core grab, the physical slave devices are taken instead
//! - XInput2 raw input subscription (`RawKeyPress`, `RawKeyRelease`, `RawButtonPress`,
//!   `RawButtonRelease`, `RawMotion`) on the root window (arrives during other clients' grabs)
//! - `_NET_WM_PING` sending and root `SubstructureNotify | StructureNotify` pong reception
//! - X-Resource (`XRes`) true PID attribution + `_NET_WM_PID` claim fallback
//! - Managed client enumeration, viewable override-redirect enumeration, pick-mode hit testing
//! - RandR primary monitor geometry lookup
//! - Verified lock-screen decision ([`screen_locked`]) and scale-change watches

use std::path::Path;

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

/// Core button bits of a pointer state mask (`Button1Mask..Button5Mask`).
const BUTTON_BITS: u16 = 0x1f00;

/// `XIAllDevices`.
const XI_ALL_DEVICES: u16 = 0;

/// One input device: id, type, enabled, attachment (the master of a slave, the paired master of
/// a master).
pub type DeviceRow = (u16, xinput::DeviceType, bool, u16);

/// Slave devices of one kind that are attached to a master now: the ones whose input reaches
/// whoever holds that master. Disabled and floating devices never do.
pub fn attached_slaves(devices: &[DeviceRow], kind: xinput::DeviceType) -> Vec<u16> {
    devices
        .iter()
        .filter(|&&(_, t, enabled, _)| enabled && t == kind)
        .map(|&(id, ..)| id)
        .collect()
}

/// The master pointer the slave pointers hang on (the visible cursor). A client's core warp
/// would move the slave it has grabbed instead, so the master is warped by id.
pub fn master_pointer(devices: &[DeviceRow]) -> Option<u16> {
    devices
        .iter()
        .find(|&&(_, t, enabled, _)| enabled && t == xinput::DeviceType::SLAVE_POINTER)
        .map(|&(.., master)| master)
        .or_else(|| {
            devices
                .iter()
                .find(|&&(_, t, ..)| t == xinput::DeviceType::MASTER_POINTER)
                .map(|&(id, ..)| id)
        })
}

/// Whether a set of slave devices may be taken from their master: only while the master has
/// nothing held. A key (or button) pressed on the master and released on a taken slave would stay
/// down on the master for good (a stuck Ctrl after Ctrl+Alt+Del), so taking waits for all-up.
pub fn may_take_slaves(keys_down: &[u8], button_mask: u16) -> bool {
    keys_down.is_empty() && button_mask & BUTTON_BITS == 0
}

fn device_list(conn: &RustConnection) -> Vec<DeviceRow> {
    xinput::xi_query_device(conn, XI_ALL_DEVICES)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| {
            r.infos
                .iter()
                .map(|d| (d.deviceid, d.type_, d.enabled, d.attachment))
                .collect()
        })
        .unwrap_or_default()
}

fn pointer_state(conn: &RustConnection, root: Window) -> Option<(i16, i16, u16)> {
    let r = conn.query_pointer(root).ok()?.reply().ok()?;
    Some((r.root_x, r.root_y, u16::from(r.mask)))
}

/// Compile-time leak-proof RAII keyboard + pointer grab guard.
///
/// The core grab is tried first. When another client already holds the keyboard or the pointer
/// (a password prompt, a snipping overlay, a stuck game), the core grab can never succeed, so the
/// physical slave devices are taken with XInput2 instead: a grabbed slave is detached from its
/// master for as long as the grab lasts, its input comes to CAD only and nothing of it reaches the
/// other client's grab. The X server gives them back on ungrab and when CAD's connection ends.
/// Dropping the guard unconditionally ungrabs everything and calls `AllowEvents(AsyncBoth)`.
pub struct CadGrabGuard<'a> {
    conn: &'a RustConnection,
    root: Window,
    xi2: bool,
    /// CAD owns the keyboard: its own core grab, or every slave keyboard.
    pub kbd: bool,
    /// CAD owns the pointer: its own core grab, or every slave pointer.
    pub ptr: bool,
    pub tries: u64,
    core_kbd: bool,
    core_ptr: bool,
    /// Slave keyboards taken from their master.
    pub kbd_slaves: Vec<u16>,
    /// Slave pointers taken from their master (the visible cursor follows them by warping).
    pub ptr_slaves: Vec<u16>,
    /// The master pointer the taken slave pointers came from.
    master_ptr: u16,
}

impl<'a> CadGrabGuard<'a> {
    pub fn try_acquire(conn: &'a RustConnection, root: Window, xi2: bool, win: Window, cursor: u32) -> Self {
        let mut g = Self {
            conn,
            root,
            xi2,
            kbd: false,
            ptr: false,
            tries: 0,
            core_kbd: false,
            core_ptr: false,
            kbd_slaves: Vec::new(),
            ptr_slaves: Vec::new(),
            master_ptr: 0,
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
                    self.core_kbd = rep.status == GrabStatus::SUCCESS;
                    self.kbd = self.core_kbd;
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
                    self.core_ptr = rep.status == GrabStatus::SUCCESS;
                    self.ptr = self.core_ptr;
                }
            }
        }
        if self.xi2 && !(self.kbd && self.ptr) {
            self.take_slaves(cursor);
        }
        let _ = self.conn.sync();
    }

    /// Take the slave devices the core grabs could not get, all or nothing per kind, and only
    /// while their master has nothing held (see [`may_take_slaves`]). Checked again after the
    /// grab: a press that slipped in between gives the devices straight back.
    fn take_slaves(&mut self, cursor: u32) {
        let Some((px, py, buttons)) = pointer_state(self.conn, self.root) else {
            return;
        };
        let want_kbd = !self.kbd && may_take_slaves(&keys_down(self.conn), 0);
        let want_ptr = !self.ptr && may_take_slaves(&[], buttons);
        if !want_kbd && !want_ptr {
            return;
        }
        let devices = device_list(self.conn);
        if want_kbd {
            let want = attached_slaves(&devices, xinput::DeviceType::SLAVE_KEYBOARD);
            let mask = XIEventMask::KEY_PRESS | XIEventMask::KEY_RELEASE;
            self.kbd_slaves = self.grab_slaves(&want, mask, x11rb::NONE);
            if !self.kbd_slaves.is_empty() && !may_take_slaves(&keys_down(self.conn), 0) {
                self.give_back(true);
            }
            self.kbd = self.core_kbd || !self.kbd_slaves.is_empty();
        }
        if want_ptr {
            self.master_ptr = master_pointer(&devices).unwrap_or(0);
            let want = if self.master_ptr == 0 {
                Vec::new()
            } else {
                attached_slaves(&devices, xinput::DeviceType::SLAVE_POINTER)
            };
            let mask = XIEventMask::BUTTON_PRESS | XIEventMask::BUTTON_RELEASE | XIEventMask::MOTION;
            self.ptr_slaves = self.grab_slaves(&want, mask, cursor);
            let after = pointer_state(self.conn, self.root).map_or(BUTTON_BITS, |p| p.2);
            if !self.ptr_slaves.is_empty() && !may_take_slaves(&[], after) {
                self.give_back(false);
            }
            // A detached pointer gets its own position: start it where the cursor is.
            for &d in &self.ptr_slaves {
                let _ = xinput::xi_warp_pointer(
                    self.conn,
                    x11rb::NONE,
                    self.root,
                    0,
                    0,
                    0,
                    0,
                    i32::from(px) << 16,
                    i32::from(py) << 16,
                    d,
                );
            }
            self.ptr = self.core_ptr || !self.ptr_slaves.is_empty();
        }
    }

    /// Grab every device in `want` on the root window (always viewable, so a page change or an
    /// unmap never drops these grabs). Anything short of all of them is released again.
    fn grab_slaves(&self, want: &[u16], mask: XIEventMask, cursor: u32) -> Vec<u16> {
        let mut got = Vec::with_capacity(want.len());
        for &d in want {
            let ok = xinput::xi_grab_device(
                self.conn,
                self.root,
                x11rb::CURRENT_TIME,
                cursor,
                d,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                xinput::GrabOwner::NO_OWNER,
                &[u32::from(mask)],
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.status == GrabStatus::SUCCESS);
            if !ok {
                break;
            }
            got.push(d);
        }
        if got.len() != want.len() {
            for &d in &got {
                let _ = xinput::xi_ungrab_device(self.conn, x11rb::CURRENT_TIME, d);
            }
            got.clear();
        }
        got
    }

    /// Move the grabs to `win` (a page change) without letting go of the devices: the core
    /// grabs are re-pointed (the server keeps a grab of the same client and just updates it), the
    /// taken slaves stay where they are (on the root window), only the slave pointers' cursor
    /// changes. Whatever is missing afterwards is tried again.
    pub fn retarget(&mut self, win: Window, cursor: u32) {
        if win == 0 {
            return;
        }
        if self.core_kbd {
            self.core_kbd = self
                .conn
                .grab_keyboard(false, win, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|r| r.status == GrabStatus::SUCCESS);
        }
        if self.core_ptr {
            let mask = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
            self.core_ptr = self
                .conn
                .grab_pointer(false, win, mask, GrabMode::ASYNC, GrabMode::ASYNC, x11rb::NONE, cursor, x11rb::CURRENT_TIME)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|r| r.status == GrabStatus::SUCCESS);
        }
        if !self.ptr_slaves.is_empty() {
            let mask = XIEventMask::BUTTON_PRESS | XIEventMask::BUTTON_RELEASE | XIEventMask::MOTION;
            let want = std::mem::take(&mut self.ptr_slaves);
            self.ptr_slaves = self.grab_slaves(&want, mask, cursor);
        }
        self.kbd = self.core_kbd || !self.kbd_slaves.is_empty();
        self.ptr = self.core_ptr || !self.ptr_slaves.is_empty();
        self.retry(win, cursor);
    }

    /// The slaves were only taken because another client held the master. Once that grab is
    /// gone, CAD's own core grab replaces them (devices plugged in later then come to CAD too).
    pub fn upgrade_to_core(&mut self, win: Window, cursor: u32) {
        if win == 0 {
            return;
        }
        if !self.kbd_slaves.is_empty()
            && self
                .conn
                .grab_keyboard(false, win, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|r| r.status == GrabStatus::SUCCESS)
        {
            self.core_kbd = true;
            self.give_back(true);
        }
        if !self.ptr_slaves.is_empty() {
            let mask = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
            let ok = self
                .conn
                .grab_pointer(false, win, mask, GrabMode::ASYNC, GrabMode::ASYNC, x11rb::NONE, cursor, x11rb::CURRENT_TIME)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|r| r.status == GrabStatus::SUCCESS);
            if ok {
                self.core_ptr = true;
                self.give_back(false);
            }
        }
        let _ = self.conn.flush();
    }

    /// Some device is held through its slaves instead of a core grab.
    pub fn uses_slaves(&self) -> bool {
        !self.kbd_slaves.is_empty() || !self.ptr_slaves.is_empty()
    }

    fn give_back(&mut self, keyboards: bool) {
        let list = if keyboards { &mut self.kbd_slaves } else { &mut self.ptr_slaves };
        for d in list.drain(..) {
            let _ = xinput::xi_ungrab_device(self.conn, x11rb::CURRENT_TIME, d);
        }
    }

    pub fn both_held(&self) -> bool {
        self.kbd && self.ptr
    }

    /// Input of this slave device comes to CAD alone.
    pub fn owns_slave(&self, deviceid: u16) -> bool {
        self.kbd_slaves.contains(&deviceid) || self.ptr_slaves.contains(&deviceid)
    }

    /// Keep the visible cursor on the position of a taken slave pointer.
    pub fn follow_pointer(&self, x: i16, y: i16) {
        if !self.ptr_slaves.is_empty() && self.master_ptr != 0 {
            let _ = xinput::xi_warp_pointer(
                self.conn,
                x11rb::NONE,
                self.root,
                0,
                0,
                0,
                0,
                i32::from(x) << 16,
                i32::from(y) << 16,
                self.master_ptr,
            );
            let _ = self.conn.flush();
        }
    }

    /// CAD's own core keyboard grab, whose keys would reach the focused window once released.
    pub fn holds_core_keyboard(&self) -> bool {
        self.core_kbd
    }

    /// The page is going away while keys are still down: keep only the core keyboard grab, moved
    /// to the root window so the unmap cannot end it, until those keys come up. Returns `false`
    /// when there is no core keyboard grab to keep.
    pub fn keep_keyboard_only(&mut self) -> bool {
        if !self.core_kbd {
            return false;
        }
        let moved = self
            .conn
            .grab_keyboard(false, self.root, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.status == GrabStatus::SUCCESS);
        if self.core_ptr {
            let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
            self.core_ptr = false;
        }
        for d in self.kbd_slaves.drain(..).chain(self.ptr_slaves.drain(..)) {
            let _ = xinput::xi_ungrab_device(self.conn, x11rb::CURRENT_TIME, d);
        }
        self.ptr = false;
        let _ = self.conn.flush();
        moved
    }
}

impl Drop for CadGrabGuard<'_> {
    fn drop(&mut self) {
        if self.core_kbd {
            let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        }
        if self.core_ptr {
            let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
        }
        for d in self.kbd_slaves.drain(..).chain(self.ptr_slaves.drain(..)) {
            let _ = xinput::xi_ungrab_device(self.conn, x11rb::CURRENT_TIME, d);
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
/// - `shown == false` (idle): `PropertyChange` (`_NET_ACTIVE_WINDOW`, `RESOURCE_MANAGER`) and
///   `StructureNotify` (root resize, XSETTINGS `MANAGER` announcements) on root; all rare.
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
        EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY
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
            if crate::procs::signal_pid(pid).is_some() {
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
        .filter(|&p| crate::procs::signal_pid(p).is_some())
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

/// True when `win` wraps a managed client descendant carrying ICCCM `WM_STATE`
/// (such as an override-redirect frame created by a reparenting WM like `nfua-wm`).
/// Requires a strict descendant so a standalone override-redirect curtain setting
/// `WM_STATE` on itself can never bypass lock-curtain detection.
pub fn wraps_managed_client(conn: &RustConnection, atoms: &Atoms, win: Window) -> bool {
    let Ok(ck) = conn.query_tree(win) else {
        return false;
    };
    let Ok(rep) = ck.reply() else {
        return false;
    };
    for &kid in rep.children.iter().rev() {
        if client_of_rec(conn, atoms, kid, 1) != 0 {
            return true;
        }
    }
    false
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
        // Resolve through `client_of` even for override-redirect root children so a reparenting
        // WM's override-redirect frame (like `nfua-wm`) resolves to its managed client window,
        // while standalone override-redirect popups still resolve to `kid`.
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

/// Viewable foreign standalone `override_redirect` windows that cover `mon` or `screen_rect`
/// (fullscreen games without a WM frame, overlays, screensavers, lock curtains alike).
/// Override-redirect WM frames that wrap a managed `WM_STATE` client (e.g. `nfua-wm` frames)
/// are skipped.
pub fn covering_overrides(
    conn: &RustConnection,
    root: Window,
    atoms: &Atoms,
    own_windows: &[Window],
    mon: (i32, i32, i32, i32),
    screen_rect: (i32, i32, i32, i32),
) -> Vec<Window> {
    overrides(conn, root, own_windows)
        .into_iter()
        .filter(|&w| !wraps_managed_client(conn, atoms, w))
        .filter(|&w| {
            let geo = geometry(conn, root, w);
            crate::hang::covers(geo, mon) || crate::hang::covers(geo, screen_rect)
        })
        .collect()
}

/// Lock programs whose fullscreen window alone proves the screen is locked. Exact, root-owned
/// system paths only: any program can open a fullscreen override-redirect window or call
/// itself a locker, but nobody else can put a file there.
pub const TRUSTED_LOCKER_EXES: &[&str] = &["/usr/bin/xsecurelock"];

/// Who owns a window that covers the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverOwner {
    /// Verified through X-Resource to be a process of a [`TRUSTED_LOCKER_EXES`] program.
    TrustedLocker,
    /// Anything else: a game, an overlay, a frozen screensaver, or an unknown client.
    Other,
}

/// True when `exe` (a `/proc/<pid>/exe` target) is one of [`TRUSTED_LOCKER_EXES`] and still
/// the root-owned regular file nobody else can write.
pub fn is_trusted_locker_exe(exe: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    TRUSTED_LOCKER_EXES.iter().any(|t| Path::new(t) == exe)
        && std::fs::symlink_metadata(exe)
            .is_ok_and(|m| m.is_file() && m.uid() == 0 && m.mode() & 0o022 == 0)
}

/// Owner of `win`, from the X server's own record of the client PID (X-Resource), never from
/// the `_NET_WM_PID` the client claims. Without X-Resource nothing can be verified.
pub fn cover_owner(conn: &RustConnection, xres_ok: bool, win: Window) -> CoverOwner {
    let Some(pid) = xres_pid(conn, xres_ok, win) else {
        return CoverOwner::Other;
    };
    match std::fs::read_link(format!("/proc/{pid}/exe")) {
        Ok(exe) if is_trusted_locker_exe(&exe) => CoverOwner::TrustedLocker,
        _ => CoverOwner::Other,
    }
}

/// The page's "the screen is locked" decision. Only verified lock state counts: the shared
/// lock watch (lock markers, lock signals, logind's lock hint) or a covering window that a
/// trusted locker provably owns. Any other fullscreen window, however it was opened, never
/// keeps the page away: it shows over it with grab retries / XI2 raw input.
pub fn screen_locked(session_locked: bool, lock_hint: bool, covers: &[CoverOwner]) -> bool {
    session_locked || lock_hint || covers.contains(&CoverOwner::TrustedLocker)
}

/// Tracks the XSETTINGS manager window so a change of `Xft/DPI` (or a new manager) wakes us.
pub struct XSettingsWatch {
    selection: Atom,
    settings: Atom,
    manager: Atom,
    owner: Window,
}

impl XSettingsWatch {
    pub fn new(conn: &RustConnection, screen_num: usize) -> Option<Self> {
        let atom = |name: &[u8]| conn.intern_atom(false, name).ok()?.reply().ok().map(|r| r.atom);
        let mut w = Self {
            selection: atom(format!("_XSETTINGS_S{screen_num}").as_bytes())?,
            settings: atom(b"_XSETTINGS_SETTINGS")?,
            manager: atom(b"MANAGER")?,
            owner: 0,
        };
        w.track(conn);
        Some(w)
    }

    /// Find the current manager and listen to its property / destroy events.
    pub fn track(&mut self, conn: &RustConnection) {
        let owner = conn
            .get_selection_owner(self.selection)
            .ok()
            .and_then(|c| c.reply().ok())
            .map_or(0, |r| r.owner);
        if owner != 0 && owner != self.owner {
            let aux = ChangeWindowAttributesAux::new()
                .event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY);
            if let Ok(ck) = conn.change_window_attributes(owner, &aux) {
                // The manager may be gone already: that error is expected and harmless.
                ck.ignore_error();
            }
        }
        self.owner = owner;
    }

    /// The settings property of the manager changed.
    pub fn is_settings_change(&self, win: Window, atom: Atom) -> bool {
        self.owner != 0 && win == self.owner && atom == self.settings
    }

    /// A new manager announced itself (`MANAGER` client message on the root window).
    pub fn is_new_manager(&self, type_: Atom, data0_1: (u32, u32)) -> bool {
        type_ == self.manager && data0_1.1 == self.selection
    }

    pub fn is_owner(&self, win: Window) -> bool {
        self.owner != 0 && win == self.owner
    }

    pub fn forget_owner(&mut self) {
        self.owner = 0;
    }
}

/// Ask RandR for screen / monitor change events on `root` (a no-op without RandR).
pub fn select_randr_events(conn: &RustConnection, root: Window) {
    if randr::query_version(conn, 1, 5).ok().and_then(|c| c.reply().ok()).is_none() {
        return;
    }
    let mask = randr::NotifyMask::SCREEN_CHANGE | randr::NotifyMask::CRTC_CHANGE | randr::NotifyMask::OUTPUT_CHANGE;
    let _ = randr::select_input(conn, root, mask);
    let _ = conn.flush();
}

/// Current root window size (follows RandR resizes; the connection setup does not).
pub fn root_size(conn: &RustConnection, root: Window) -> Option<(i32, i32)> {
    let g = conn.get_geometry(root).ok()?.reply().ok()?;
    Some((g.width as i32, g.height as i32))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_verified_lock_state_counts_as_locked() {
        use CoverOwner::{Other, TrustedLocker};
        // A fullscreen game, a frozen screensaver overlay or any other covering window: show.
        assert!(!screen_locked(false, false, &[]));
        assert!(!screen_locked(false, false, &[Other]));
        assert!(!screen_locked(false, false, &[Other, Other]));
        // Lock watch (markers / signals) or logind's lock hint: refuse.
        assert!(screen_locked(true, false, &[]));
        assert!(screen_locked(false, true, &[Other]));
        // A covering window of the real locker program: refuse.
        assert!(screen_locked(false, false, &[Other, TrustedLocker]));
    }

    #[test]
    fn only_attached_enabled_slaves_of_the_kind_are_taken() {
        use xinput::DeviceType as T;
        let devices: Vec<DeviceRow> = vec![
            (2, T::MASTER_POINTER, true, 3),
            (3, T::MASTER_KEYBOARD, true, 2),
            (4, T::SLAVE_POINTER, true, 2),
            (5, T::SLAVE_KEYBOARD, true, 3),
            (6, T::SLAVE_POINTER, true, 2),
            (7, T::SLAVE_KEYBOARD, true, 3),
            (8, T::FLOATING_SLAVE, true, 0),
            (9, T::SLAVE_KEYBOARD, false, 3),
        ];
        assert_eq!(attached_slaves(&devices, T::SLAVE_KEYBOARD), vec![5, 7]);
        assert_eq!(attached_slaves(&devices, T::SLAVE_POINTER), vec![4, 6]);
        assert_eq!(master_pointer(&devices), Some(2));
        let masters_only: Vec<DeviceRow> = vec![(3, T::MASTER_KEYBOARD, true, 2), (2, T::MASTER_POINTER, true, 3)];
        assert_eq!(master_pointer(&masters_only), Some(2));
        assert!(attached_slaves(&masters_only, T::SLAVE_KEYBOARD).is_empty());
        assert_eq!(master_pointer(&[]), None);
    }

    #[test]
    fn slaves_are_taken_only_while_their_master_holds_nothing() {
        // A held key or button would stay down on the master for good once its release went to
        // the detached slave instead.
        assert!(may_take_slaves(&[], 0));
        assert!(!may_take_slaves(&[37], 0), "Ctrl still down after Ctrl+Alt+Del");
        assert!(!may_take_slaves(&[], 0x0100), "button 1 down");
        assert!(!may_take_slaves(&[], 0x1000), "button 5 down");
        // Modifier and lock bits alone (Caps / Num Lock on) are no held buttons.
        assert!(may_take_slaves(&[], 0x0002 | 0x0010));
    }

    #[test]
    fn trusted_locker_needs_the_exact_system_path() {
        // This test binary, a copy named like the locker, or a relative name never pass.
        let me = std::env::current_exe().expect("current_exe");
        assert!(!is_trusted_locker_exe(&me));
        let dir = std::env::temp_dir().join(format!("nfua-cad-locker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("xsecurelock");
        std::fs::write(&fake, "#!/bin/sh\n").unwrap();
        assert!(!is_trusted_locker_exe(&fake));
        assert!(!is_trusted_locker_exe(Path::new("xsecurelock")));
        assert!(!is_trusted_locker_exe(Path::new("/usr/bin/xsecurelock (deleted)")));
        let _ = std::fs::remove_dir_all(&dir);
        // The real path passes only while it is root's regular file.
        let real = Path::new(TRUSTED_LOCKER_EXES[0]);
        let root_owned = {
            use std::os::unix::fs::MetadataExt;
            std::fs::symlink_metadata(real).is_ok_and(|m| m.is_file() && m.uid() == 0 && m.mode() & 0o022 == 0)
        };
        assert_eq!(is_trusted_locker_exe(real), root_owned);
    }
}
