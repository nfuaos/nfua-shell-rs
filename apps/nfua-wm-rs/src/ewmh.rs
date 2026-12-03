//! ICCCM / EWMH plumbing: atoms, `WM_Sn` ownership, root properties and monitor detection.

use crate::geom::Rect;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _,
    CreateWindowAux, EventMask, PropMode, StackMode, Window, WindowClass,
};
use x11rb::protocol::{ErrorKind, Event};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

pub const WM_NAME: &str = "nfua-wm";
/// `_NET_WM_DESKTOP` value for windows shown on every desktop.
pub const ALL_DESKTOPS: u32 = 0xFFFF_FFFF;
/// How long `--replace` waits for the previous window manager to let go.
const REPLACE_TIMEOUT: Duration = Duration::from_secs(15);

x11rb::atom_manager! {
    pub Atoms: AtomsCookie {
        UTF8_STRING, MANAGER,
        WM_PROTOCOLS, WM_DELETE_WINDOW, WM_TAKE_FOCUS, WM_STATE, WM_CHANGE_STATE, WM_WINDOW_ROLE,
        _MOTIF_WM_HINTS,
        _NET_WM_PING, _NET_WM_ICON,
        _NET_WM_SYNC_REQUEST, _NET_WM_SYNC_REQUEST_COUNTER, _NET_WM_BYPASS_COMPOSITOR,
        _NET_WM_FRAME_DRAWN, _NET_WM_FRAME_TIMINGS,
        // Floating geometry of a maximized / fullscreen window, kept across WM restarts.
        _NFUA_WM_RESTORE,
        // Snap zone number of a window that fills a half or quarter.
        _NFUA_WM_SNAP,
        // Marks menus and switchers of the shell that manage themselves.
        _NFUA_SHELL_POPUP,
        // Root ClientMessage sent by NFUA launchers so the WM shows the animated AppStarting cursor.
        _NFUA_APP_STARTING,
        // Root CARDINAL (1/0): whether a non-shell, non-hidden fullscreen client is on the current desktop.
        _NFUA_FULLSCREEN_ACTIVE,
        _NET_SUPPORTED, _NET_SUPPORTING_WM_CHECK,
        _NET_CLIENT_LIST, _NET_CLIENT_LIST_STACKING, _NET_ACTIVE_WINDOW,
        _NET_NUMBER_OF_DESKTOPS, _NET_CURRENT_DESKTOP, _NET_DESKTOP_NAMES,
        _NET_DESKTOP_GEOMETRY, _NET_DESKTOP_VIEWPORT, _NET_WORKAREA, _NET_SHOWING_DESKTOP,
        _NET_CLOSE_WINDOW, _NET_MOVERESIZE_WINDOW, _NET_WM_MOVERESIZE, _NET_RESTACK_WINDOW,
        _NET_REQUEST_FRAME_EXTENTS, _NET_FRAME_EXTENTS,
        _NET_WM_NAME, _NET_WM_DESKTOP, _NET_WM_PID, _NET_WM_USER_TIME, _NET_WM_USER_TIME_WINDOW,
        _NET_WM_STRUT, _NET_WM_STRUT_PARTIAL,
        _NET_WM_ALLOWED_ACTIONS,
        _NET_WM_ACTION_MOVE, _NET_WM_ACTION_RESIZE, _NET_WM_ACTION_MINIMIZE,
        _NET_WM_ACTION_MAXIMIZE_HORZ, _NET_WM_ACTION_MAXIMIZE_VERT, _NET_WM_ACTION_FULLSCREEN,
        _NET_WM_ACTION_CHANGE_DESKTOP, _NET_WM_ACTION_CLOSE, _NET_WM_ACTION_ABOVE, _NET_WM_ACTION_BELOW,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DESKTOP, _NET_WM_WINDOW_TYPE_DOCK, _NET_WM_WINDOW_TYPE_TOOLBAR,
        _NET_WM_WINDOW_TYPE_MENU, _NET_WM_WINDOW_TYPE_UTILITY, _NET_WM_WINDOW_TYPE_SPLASH,
        _NET_WM_WINDOW_TYPE_DIALOG, _NET_WM_WINDOW_TYPE_DROPDOWN_MENU, _NET_WM_WINDOW_TYPE_POPUP_MENU,
        _NET_WM_WINDOW_TYPE_TOOLTIP, _NET_WM_WINDOW_TYPE_NOTIFICATION, _NET_WM_WINDOW_TYPE_COMBO,
        _NET_WM_WINDOW_TYPE_DND, _NET_WM_WINDOW_TYPE_NORMAL,
        _NET_WM_STATE,
        _NET_WM_STATE_MODAL, _NET_WM_STATE_STICKY, _NET_WM_STATE_MAXIMIZED_VERT,
        _NET_WM_STATE_MAXIMIZED_HORZ, _NET_WM_STATE_SKIP_TASKBAR, _NET_WM_STATE_SKIP_PAGER,
        _NET_WM_STATE_HIDDEN, _NET_WM_STATE_FULLSCREEN, _NET_WM_STATE_ABOVE, _NET_WM_STATE_BELOW,
        _NET_WM_STATE_DEMANDS_ATTENTION, _NET_WM_STATE_FOCUSED,
    }
}

impl Atoms {
    /// Everything advertised in `_NET_SUPPORTED`.
    pub fn supported(&self) -> Vec<u32> {
        vec![
            self._NET_SUPPORTED, self._NET_SUPPORTING_WM_CHECK,
            self._NET_CLIENT_LIST, self._NET_CLIENT_LIST_STACKING, self._NET_ACTIVE_WINDOW,
            self._NET_NUMBER_OF_DESKTOPS, self._NET_CURRENT_DESKTOP, self._NET_DESKTOP_NAMES,
            self._NET_DESKTOP_GEOMETRY, self._NET_DESKTOP_VIEWPORT, self._NET_WORKAREA,
            self._NET_SHOWING_DESKTOP, self._NET_CLOSE_WINDOW, self._NET_MOVERESIZE_WINDOW,
            self._NET_WM_MOVERESIZE, self._NET_RESTACK_WINDOW, self._NET_REQUEST_FRAME_EXTENTS,
            self._NET_FRAME_EXTENTS, self._NET_WM_NAME, self._NET_WM_DESKTOP, self._NET_WM_USER_TIME,
            self._NET_WM_USER_TIME_WINDOW, self._NET_WM_STRUT, self._NET_WM_STRUT_PARTIAL,
            self._NET_WM_PING, self._NET_WM_ICON, self._NET_WM_SYNC_REQUEST,
            self._NET_WM_SYNC_REQUEST_COUNTER, self._NET_WM_BYPASS_COMPOSITOR,
            // A promise to every client with an extended counter; kept in `framesync`.
            self._NET_WM_FRAME_DRAWN, self._NET_WM_FRAME_TIMINGS,
            self._NET_WM_ALLOWED_ACTIONS, self._NET_WM_ACTION_MOVE, self._NET_WM_ACTION_RESIZE,
            self._NET_WM_ACTION_MINIMIZE, self._NET_WM_ACTION_MAXIMIZE_HORZ,
            self._NET_WM_ACTION_MAXIMIZE_VERT, self._NET_WM_ACTION_FULLSCREEN,
            self._NET_WM_ACTION_CHANGE_DESKTOP, self._NET_WM_ACTION_CLOSE,
            self._NET_WM_ACTION_ABOVE, self._NET_WM_ACTION_BELOW,
            self._NET_WM_WINDOW_TYPE, self._NET_WM_WINDOW_TYPE_DESKTOP, self._NET_WM_WINDOW_TYPE_DOCK,
            self._NET_WM_WINDOW_TYPE_TOOLBAR, self._NET_WM_WINDOW_TYPE_MENU,
            self._NET_WM_WINDOW_TYPE_UTILITY, self._NET_WM_WINDOW_TYPE_SPLASH,
            self._NET_WM_WINDOW_TYPE_DIALOG, self._NET_WM_WINDOW_TYPE_DROPDOWN_MENU,
            self._NET_WM_WINDOW_TYPE_POPUP_MENU, self._NET_WM_WINDOW_TYPE_TOOLTIP,
            self._NET_WM_WINDOW_TYPE_NOTIFICATION, self._NET_WM_WINDOW_TYPE_COMBO,
            self._NET_WM_WINDOW_TYPE_DND, self._NET_WM_WINDOW_TYPE_NORMAL,
            self._NET_WM_STATE, self._NET_WM_STATE_MODAL, self._NET_WM_STATE_STICKY,
            self._NET_WM_STATE_MAXIMIZED_VERT, self._NET_WM_STATE_MAXIMIZED_HORZ,
            self._NET_WM_STATE_SKIP_TASKBAR, self._NET_WM_STATE_SKIP_PAGER, self._NET_WM_STATE_HIDDEN,
            self._NET_WM_STATE_FULLSCREEN, self._NET_WM_STATE_ABOVE, self._NET_WM_STATE_BELOW,
            self._NET_WM_STATE_DEMANDS_ATTENTION, self._NET_WM_STATE_FOCUSED,
        ]
    }
}

/// Connection plus everything that stays constant for the lifetime of the WM.
pub struct Ewmh {
    pub conn: RustConnection,
    pub screen: usize,
    pub root: Window,
    pub atoms: Atoms,
    /// Owns `WM_Sn`, backs `_NET_SUPPORTING_WM_CHECK`, holds the focus when no client has it and
    /// marks the ceiling below which every managed frame is stacked.
    pub check: Window,
}

impl Ewmh {
    /// Connect and become the window manager. `Err` is a user-readable reason.
    pub fn acquire(replace: bool) -> Result<Self, String> {
        let (conn, screen) = x11rb::connect(None).map_err(|e| format!("cannot open the X display: {e}"))?;
        let root = conn.setup().roots[screen].root;
        let setup = || -> Result<(Atoms, u32, Window), ReplyError> {
            let atoms = Atoms::new(&conn)?.reply()?;
            let sel = conn.intern_atom(false, format!("WM_S{screen}").as_bytes())?.reply()?.atom;
            let owner = conn.get_selection_owner(sel)?.reply()?.owner;
            Ok((atoms, sel, owner))
        };
        let (atoms, sel, previous) = setup().map_err(|e| format!("X setup failed: {e}"))?;
        if previous != x11rb::NONE && !replace {
            return Err(format!("another window manager owns WM_S{screen} (use --replace)"));
        }
        let x = |e: &dyn std::fmt::Display| format!("cannot take WM_S{screen}: {e}");

        let check = conn.generate_id().map_err(|e| x(&e))?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT, check, root, -100, -100, 1, 1, 0,
            WindowClass::INPUT_ONLY, x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new()
                .override_redirect(1)
                .event_mask(EventMask::PROPERTY_CHANGE),
        )
        .map_err(|e| x(&e))?;
        let ewmh = Self { conn, screen, root, atoms, check };
        let time = ewmh.server_time(&mut |_| {}).map_err(|e| x(&e))?;

        let c = &ewmh.conn;
        c.set_selection_owner(check, sel, time).map_err(|e| x(&e))?;
        let owner = c
            .get_selection_owner(sel)
            .map_err(|e| x(&e))?
            .reply()
            .map_err(|e| x(&e))?
            .owner;
        if owner != check {
            return Err(format!("WM_S{screen} was taken by another client"));
        }
        let announce = ClientMessageEvent::new(32, root, atoms.MANAGER, [time, sel, check, 0, 0]);
        c.send_event(false, root, EventMask::STRUCTURE_NOTIFY, announce).map_err(|e| x(&e))?;
        c.flush().map_err(|e| x(&e))?;

        let deadline = Instant::now() + REPLACE_TIMEOUT;
        if previous != x11rb::NONE {
            ewmh.wait_until_gone(previous, deadline)?;
        }
        ewmh.claim_root(deadline, previous != x11rb::NONE)?;
        Ok(ewmh)
    }

    fn wait_until_gone(&self, win: Window, deadline: Instant) -> Result<(), String> {
        while Instant::now() < deadline {
            // Polling the window itself covers both a clean DestroyNotify and an owner that died
            // before our event selection landed.
            let alive = self.conn.get_window_attributes(win).is_ok_and(|c| c.reply().is_ok());
            if !alive {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Err("the previous window manager did not let go in time".to_string())
    }

    /// Select `SubstructureRedirect` on the root; only one client can hold it.
    fn claim_root(&self, deadline: Instant, retry: bool) -> Result<(), String> {
        let mask = EventMask::SUBSTRUCTURE_REDIRECT
            | EventMask::SUBSTRUCTURE_NOTIFY
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::FOCUS_CHANGE
            | EventMask::PROPERTY_CHANGE;
        loop {
            let res = self
                .conn
                .change_window_attributes(self.root, &ChangeWindowAttributesAux::new().event_mask(mask))
                .map_err(|e| e.to_string())?
                .check();
            match res {
                Ok(()) => return Ok(()),
                // The old WM can destroy its selection window a moment before it disconnects.
                Err(ReplyError::X11Error(ref e)) if e.error_kind == ErrorKind::Access => {
                    if !retry || Instant::now() >= deadline {
                        return Err("another window manager is running".to_string());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(format!("cannot manage the root window: {e}")),
            }
        }
    }

    /// Current X server time through a zero-length property append. Other events read while
    /// waiting are handed to `other` in order.
    pub fn server_time(&self, other: &mut dyn FnMut(Event)) -> Result<u32, ReplyError> {
        self.conn.change_property8(
            PropMode::APPEND, self.check, self.atoms._NET_WM_NAME, self.atoms.UTF8_STRING, b"",
        )?;
        self.conn.flush()?;
        loop {
            match self.conn.wait_for_event()? {
                Event::PropertyNotify(e) if e.window == self.check => return Ok(e.time),
                e => other(e),
            }
        }
    }

    /// Publish the identity of this WM and drop stale state of a previous one.
    pub fn publish_identity(&self) {
        let (c, a) = (&self.conn, &self.atoms);
        for win in [self.root, self.check] {
            self.set_windows(win, a._NET_SUPPORTING_WM_CHECK, &[self.check]);
        }
        let _ = c.change_property8(
            PropMode::REPLACE, self.check, a._NET_WM_NAME, a.UTF8_STRING, WM_NAME.as_bytes(),
        );
        self.set_cardinals(self.check, a._NET_WM_PID, &[std::process::id()]);
        let _ = c.change_property32(
            PropMode::REPLACE, self.root, a._NET_SUPPORTED, AtomEnum::ATOM, &a.supported(),
        );
        self.set_cardinals(self.root, a._NET_DESKTOP_VIEWPORT, &[0, 0]);
        let _ = c.map_window(self.check);
    }

    /// Remove the properties that claim a window manager is running.
    pub fn retract_identity(&self) {
        let a = &self.atoms;
        for p in [
            a._NET_SUPPORTING_WM_CHECK, a._NET_SUPPORTED, a._NET_CLIENT_LIST,
            a._NET_CLIENT_LIST_STACKING, a._NET_ACTIVE_WINDOW, a._NET_WORKAREA, a._NET_SHOWING_DESKTOP,
        ] {
            let _ = self.conn.delete_property(self.root, p);
        }
    }

    pub fn publish_desktops(&self, count: u32, current: u32) {
        let a = &self.atoms;
        self.set_cardinals(self.root, a._NET_NUMBER_OF_DESKTOPS, &[count]);
        self.set_cardinals(self.root, a._NET_CURRENT_DESKTOP, &[current]);
        let names: Vec<u8> = (1..=count).flat_map(|n| format!("Desktop {n}\0").into_bytes()).collect();
        let _ = self.conn.change_property8(
            PropMode::REPLACE, self.root, a._NET_DESKTOP_NAMES, a.UTF8_STRING, &names,
        );
    }

    pub fn publish_geometry(&self, screen: Rect, workarea: Rect, desktops: u32) {
        let a = &self.atoms;
        self.set_cardinals(self.root, a._NET_DESKTOP_GEOMETRY, &[screen.w as u32, screen.h as u32]);
        let one = [workarea.x as u32, workarea.y as u32, workarea.w as u32, workarea.h as u32];
        let all: Vec<u32> = (0..desktops).flat_map(|_| one).collect();
        self.set_cardinals(self.root, a._NET_WORKAREA, &all);
    }

    pub fn set_windows(&self, win: Window, prop: u32, vals: &[u32]) {
        let _ = self.conn.change_property32(PropMode::REPLACE, win, prop, AtomEnum::WINDOW, vals);
    }

    pub fn set_cardinals(&self, win: Window, prop: u32, vals: &[u32]) {
        let _ = self.conn.change_property32(PropMode::REPLACE, win, prop, AtomEnum::CARDINAL, vals);
    }

    /// 32-bit property values, empty when missing.
    pub fn get32(&self, win: Window, prop: u32, kind: impl Into<u32>, max: u32) -> Vec<u32> {
        self.conn
            .get_property(false, win, prop, kind.into(), 0, max)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(Iterator::collect))
            .unwrap_or_default()
    }

    /// Put the ceiling just above `topmost`, or at the bottom of the stack when nothing is managed.
    pub fn place_ceiling(&self, topmost: Option<Window>) {
        let aux = match topmost {
            Some(w) => ConfigureWindowAux::new().sibling(w).stack_mode(StackMode::ABOVE),
            None => ConfigureWindowAux::new().stack_mode(StackMode::BELOW),
        };
        let _ = self.conn.configure_window(self.check, &aux);
    }

    pub fn watch_monitors(&self) {
        let mask = randr::NotifyMask::SCREEN_CHANGE | randr::NotifyMask::CRTC_CHANGE;
        let _ = self.conn.randr_select_input(self.root, mask);
    }

    /// Whole-screen rectangle.
    pub fn screen_rect(&self) -> Rect {
        let s = &self.conn.setup().roots[self.screen];
        self.conn
            .get_geometry(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|g| Rect::new(0, 0, i32::from(g.width), i32::from(g.height)))
            .unwrap_or(Rect::new(0, 0, i32::from(s.width_in_pixels), i32::from(s.height_in_pixels)))
    }

    /// Active monitors, primary first. Never empty.
    pub fn monitors(&self, screen: Rect) -> Vec<Rect> {
        let mut mons: Vec<(bool, Rect)> = self
            .conn
            .randr_get_monitors(self.root, true)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| {
                r.monitors
                    .iter()
                    .filter(|m| m.width > 0 && m.height > 0)
                    .map(|m| {
                        let r = Rect::new(m.x.into(), m.y.into(), m.width.into(), m.height.into());
                        (m.primary, r)
                    })
                    .collect()
            })
            .unwrap_or_default();
        mons.sort_by_key(|(primary, _)| !primary);
        let mut out: Vec<Rect> = mons.into_iter().map(|(_, r)| r).collect();
        out.dedup(); // mirrored outputs
        if out.is_empty() {
            out.push(screen);
        }
        out
    }
}
