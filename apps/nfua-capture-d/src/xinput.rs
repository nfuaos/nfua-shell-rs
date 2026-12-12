//! The Alt+Z bar's input on an account that cannot read keyboards under `/dev/input` (the usual
//! case): an X11 grab instead of a kernel one.
//!
//! - One X connection per open bar, made at bar open and closed when the bar is idle again (the
//!   server drops every grab of a client that goes away, so a crash cannot leave one behind).
//! - The keyboard is grabbed: Esc, Alt+Z, arrows, Tab, Enter and Space reach the bar and never
//!   the game (nor the desktop's hotkeys). The pointer is grabbed too when the game holds no
//!   pointer grab of its own: clicks on the bar do not reach the game, the X cursor is hidden
//!   (the bar draws its own) and put back where it was when the bar closes.
//! - Keys, buttons and motion are read as XInput2 raw events and handed on as evdev codes
//!   (X keycode - 8), so both paths share one translation.
//! - The grabs are made on a private 1x1 input-only window off screen, never on the root
//!   window: the server withholds raw events from a client whose grab sits on the root window
//!   (it assumes the grab delivered them, which a core grab does not). Input-only and off screen,
//!   it is never drawn, overlaps nothing, and no pointer ever enters it.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, RawFd};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    ConnectionExt as _, CreateGCAux, CreateWindowAux, Cursor, EventMask, GrabMode, GrabStatus, KeyButMask, Rectangle, Window, WindowClass,
};
use x11rb::protocol::Event as XEvent;
use x11rb::rust_connection::RustConnection;

use crate::input::{Event, InputDev, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, EV_KEY, EV_REL, REL_X, REL_Y};

/// `XIAllMasterDevices`.
const ALL_MASTER: u16 = 1;
/// X keycodes are evdev codes + 8 (evdev / libinput drivers).
const KEYCODE_OFFSET: u32 = 8;

pub struct XBarInput {
    conn: RustConnection,
    root: Window,
    /// The grab window (input-only, 1x1, off screen, override-redirect).
    win: Window,
    /// An empty cursor shown during the pointer grab.
    blank: Cursor,
    /// Where the pointer was when grabbed (put back on release).
    home: Cell<(i16, i16)>,
    queue: RefCell<VecDeque<Event>>,
    keyboard_grabbed: Cell<bool>,
    pointer_grabbed: Cell<bool>,
    /// Sub-count motion carried over to the next event.
    rest: Cell<(f64, f64)>,
}

/// The connection broke (server gone): treated like an unplugged device.
fn gone<E>(_: E) -> io::Error {
    io::Error::from_raw_os_error(libc::ENODEV)
}

fn fp(v: xinput::Fp3232) -> f64 {
    v.integral as f64 + v.frac as f64 / 4_294_967_296.0
}

impl XBarInput {
    /// Connect to `$DISPLAY` and listen to raw input on the root window. `None`: no X server, or
    /// no XInput 2.1 (raw events during grabs).
    pub fn connect() -> Option<XBarInput> {
        Self::connect_to(None)
    }

    pub fn connect_to(display: Option<&str>) -> Option<XBarInput> {
        let (conn, screen) = RustConnection::connect(display).ok()?;
        let root = conn.setup().roots.get(screen)?.root;
        conn.extension_information(xinput::X11_EXTENSION_NAME).ok()??;
        let v = conn.xinput_xi_query_version(2, 2).ok()?.reply().ok()?;
        if (v.major_version, v.minor_version) < (2, 1) {
            return None;
        }
        let mask = xinput::XIEventMask::RAW_KEY_PRESS
            | xinput::XIEventMask::RAW_KEY_RELEASE
            | xinput::XIEventMask::RAW_BUTTON_PRESS
            | xinput::XIEventMask::RAW_BUTTON_RELEASE
            | xinput::XIEventMask::RAW_MOTION;
        conn.xinput_xi_select_events(root, &[xinput::EventMask { deviceid: ALL_MASTER, mask: vec![mask] }]).ok()?.check().ok()?;
        let win = conn.generate_id().ok()?;
        let aux = CreateWindowAux::new().override_redirect(1);
        conn.create_window(0, win, root, -16, -16, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &aux).ok()?.check().ok()?;
        conn.map_window(win).ok()?;
        // An all-clear 1x1 bitmap as both image and mask: an invisible cursor.
        let (pix, gc, blank) = (conn.generate_id().ok()?, conn.generate_id().ok()?, conn.generate_id().ok()?);
        conn.create_pixmap(1, pix, root, 1, 1).ok()?;
        conn.create_gc(gc, pix, &CreateGCAux::new().foreground(0)).ok()?;
        conn.poly_fill_rectangle(pix, gc, &[Rectangle { x: 0, y: 0, width: 1, height: 1 }]).ok()?;
        conn.create_cursor(blank, pix, pix, 0, 0, 0, 0, 0, 0, 0, 0).ok()?;
        conn.free_gc(gc).ok()?;
        conn.free_pixmap(pix).ok()?;
        conn.get_input_focus().ok()?.reply().ok()?;
        Some(XBarInput {
            conn,
            root,
            win,
            blank,
            home: Cell::new((0, 0)),
            queue: RefCell::new(VecDeque::new()),
            keyboard_grabbed: Cell::new(false),
            pointer_grabbed: Cell::new(false),
            rest: Cell::new((0.0, 0.0)),
        })
    }

    /// `true` while the pointer is grabbed too (the game held no pointer grab).
    pub fn pointer_grabbed(&self) -> bool {
        self.pointer_grabbed.get()
    }

    /// Move every event the connection has (socket or its own buffer) into the queue.
    fn fill(&self) -> io::Result<()> {
        while let Some(e) = self.conn.poll_for_event().map_err(gone)? {
            self.translate(e);
        }
        Ok(())
    }

    fn translate(&self, e: XEvent) {
        let mut q = self.queue.borrow_mut();
        let key = |detail: u32| detail.checked_sub(KEYCODE_OFFSET).and_then(|c| u16::try_from(c).ok());
        let button = |detail: u32| match detail {
            1 => Some(BTN_LEFT),
            2 => Some(BTN_MIDDLE),
            3 => Some(BTN_RIGHT),
            // 4-7: wheel, not a button the bar uses.
            _ => None,
        };
        match e {
            XEvent::XinputRawKeyPress(k) => {
                let repeat = u32::from(k.flags) & u32::from(xinput::KeyEventFlags::KEY_REPEAT) != 0;
                if let Some(code) = key(k.detail) {
                    q.push_back(Event { ty: EV_KEY, code, value: if repeat { 2 } else { 1 } });
                }
            }
            XEvent::XinputRawKeyRelease(k) => {
                if let Some(code) = key(k.detail) {
                    q.push_back(Event { ty: EV_KEY, code, value: 0 });
                }
            }
            XEvent::XinputRawButtonPress(b) => {
                if let Some(code) = button(b.detail) {
                    q.push_back(Event { ty: EV_KEY, code, value: 1 });
                }
            }
            XEvent::XinputRawButtonRelease(b) => {
                if let Some(code) = button(b.detail) {
                    q.push_back(Event { ty: EV_KEY, code, value: 0 });
                }
            }
            XEvent::XinputRawMotion(m) => {
                let (mut dx, mut dy) = self.rest.get();
                let mut vals = m.axisvalues_raw.iter();
                for axis in 0..(m.valuator_mask.len() * 32) {
                    if m.valuator_mask[axis / 32] & (1 << (axis % 32)) == 0 {
                        continue;
                    }
                    let Some(&v) = vals.next() else { break };
                    match axis {
                        0 => dx += fp(v),
                        1 => dy += fp(v),
                        _ => {}
                    }
                }
                let (ix, iy) = (dx.trunc(), dy.trunc());
                self.rest.set((dx - ix, dy - iy));
                if ix != 0.0 {
                    q.push_back(Event { ty: EV_REL, code: REL_X, value: ix as i32 });
                }
                if iy != 0.0 {
                    q.push_back(Event { ty: EV_REL, code: REL_Y, value: iy as i32 });
                }
            }
            _ => {}
        }
    }
}

impl InputDev for XBarInput {
    fn fd(&self) -> RawFd {
        self.conn.stream().as_raw_fd()
    }

    fn set_grab(&self, on: bool) -> io::Result<()> {
        let c = &self.conn;
        if on {
            let r = c.grab_keyboard(false, self.win, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC).map_err(gone)?.reply().map_err(gone)?;
            if r.status != GrabStatus::SUCCESS {
                // Another client holds the keyboard (a hotkey still down, a game's own grab).
                return Err(io::Error::from_raw_os_error(libc::EAGAIN));
            }
            self.keyboard_grabbed.set(true);
            let at = c.query_pointer(self.root).map_err(gone)?.reply().map_err(gone)?;
            self.home.set((at.root_x, at.root_y));
            // Best effort: a game that holds its own pointer grab keeps it, the bar still works.
            let p = c
                .grab_pointer(false, self.win, EventMask::NO_EVENT, GrabMode::ASYNC, GrabMode::ASYNC, x11rb::NONE, self.blank, x11rb::CURRENT_TIME)
                .map_err(gone)?
                .reply();
            self.pointer_grabbed.set(p.is_ok_and(|r| r.status == GrabStatus::SUCCESS));
            self.rest.set((0.0, 0.0));
        } else {
            if self.pointer_grabbed.take() {
                // The cursor goes back to where the game left it before the game sees it again.
                let (x, y) = self.home.get();
                c.warp_pointer(x11rb::NONE, self.root, 0, 0, 0, 0, x, y).map_err(gone)?;
                c.ungrab_pointer(x11rb::CURRENT_TIME).map_err(gone)?;
            }
            if self.keyboard_grabbed.take() {
                c.ungrab_keyboard(x11rb::CURRENT_TIME).map_err(gone)?;
            }
            // A round trip: the ungrab is done when this returns.
            c.get_input_focus().map_err(gone)?.reply().map_err(gone)?;
        }
        Ok(())
    }

    fn anything_held(&self) -> io::Result<bool> {
        let keys = self.conn.query_keymap().map_err(gone)?.reply().map_err(gone)?.keys.iter().any(|&b| b != 0);
        let mask = self.conn.query_pointer(self.root).map_err(gone)?.reply().map_err(gone)?.mask;
        let buttons = u16::from(mask) & u16::from(KeyButMask::BUTTON1 | KeyButMask::BUTTON2 | KeyButMask::BUTTON3) != 0;
        Ok(keys || buttons)
    }

    fn read_events(&self) -> io::Result<Vec<Event>> {
        let r = self.fill();
        let out: Vec<Event> = self.queue.borrow_mut().drain(..).collect();
        match r {
            Err(e) if out.is_empty() => Err(e),
            _ => Ok(out),
        }
    }

    fn pending(&self) -> bool {
        let _ = self.fill();
        !self.queue.borrow().is_empty()
    }
}

/// Against a real X server: a hidden test display given as `NFUA_CAPTURE_TEST_DISPLAY=:1NN`
/// (only `:100` and up; skipped otherwise). Input is injected with XTEST keycodes.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{Action, InputNote, InputOwner};
    use nfua_capture_proto::ctl::CtlMap;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use x11rb::protocol::xtest::ConnectionExt as _;

    const ESC: u8 = 9;
    const Z: u8 = 52;
    const ALT_L: u8 = 64;
    const RIGHT: u8 = 114;

    fn test_display() -> Option<String> {
        let d = std::env::var("NFUA_CAPTURE_TEST_DISPLAY").ok()?;
        let n: u32 = d.strip_prefix(':')?.split('.').next()?.parse().ok()?;
        (n >= 100).then_some(d)
    }

    struct Peer {
        c: RustConnection,
        root: Window,
    }

    impl Peer {
        fn new(d: &str) -> Peer {
            let (c, s) = RustConnection::connect(Some(d)).unwrap();
            let root = c.setup().roots[s].root;
            Peer { c, root }
        }
        fn fake(&self, ty: u8, detail: u8) {
            self.c.xtest_fake_input(ty, detail, x11rb::CURRENT_TIME, self.root, 0, 0, 0).unwrap();
            self.c.get_input_focus().unwrap().reply().unwrap();
        }
        fn tap(&self, key: u8) {
            self.fake(2, key);
            self.fake(3, key);
        }
        fn move_by(&self, dx: i16, dy: i16) {
            // XTEST relative motion: detail 1.
            self.c.xtest_fake_input(6, 1, x11rb::CURRENT_TIME, self.root, dx, dy, 0).unwrap();
            self.c.get_input_focus().unwrap().reply().unwrap();
        }
        /// Can this other client take the keyboard? (`true`: nobody holds it.) Let go at once.
        fn keyboard_free(&self) -> bool {
            let r = self.c.grab_keyboard(false, self.root, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC).unwrap().reply().unwrap();
            let ok = r.status == GrabStatus::SUCCESS;
            if ok {
                self.c.ungrab_keyboard(x11rb::CURRENT_TIME).unwrap();
                self.c.get_input_focus().unwrap().reply().unwrap();
            }
            ok
        }
        fn pointer(&self) -> (i16, i16) {
            let p = self.c.query_pointer(self.root).unwrap().reply().unwrap();
            (p.root_x, p.root_y)
        }
        /// A focused "game" window that listens to keys: how many key presses reached it.
        fn game_window(&self) -> Window {
            use x11rb::protocol::xproto::InputFocus;
            let w = self.c.generate_id().unwrap();
            let aux = CreateWindowAux::new().event_mask(EventMask::KEY_PRESS | EventMask::BUTTON_PRESS).override_redirect(1);
            self.c.create_window(0, w, self.root, 0, 0, 640, 480, 0, WindowClass::INPUT_OUTPUT, 0, &aux).unwrap();
            self.c.map_window(w).unwrap();
            self.c.get_input_focus().unwrap().reply().unwrap();
            self.c.set_input_focus(InputFocus::POINTER_ROOT, w, x11rb::CURRENT_TIME).unwrap();
            self.c.get_input_focus().unwrap().reply().unwrap();
            w
        }
        fn game_presses(&self) -> usize {
            std::thread::sleep(Duration::from_millis(50));
            let mut n = 0;
            while let Some(e) = self.c.poll_for_event().unwrap() {
                if matches!(e, XEvent::KeyPress(_) | XEvent::ButtonPress(_)) {
                    n += 1;
                }
            }
            n
        }
        fn clients(&self) -> usize {
            use x11rb::protocol::res::ConnectionExt as _;
            self.c.res_query_clients().unwrap().reply().unwrap().clients.len()
        }
    }

    fn wait_notes(owner: &InputOwner, f: impl Fn(&[InputNote]) -> bool) -> Vec<InputNote> {
        let t0 = Instant::now();
        let mut got = Vec::new();
        while t0.elapsed() < Duration::from_secs(3) {
            got.extend(owner.notes());
            if f(&got) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        got
    }

    fn page() -> Arc<CtlMap> {
        let (_fd, ctl) = CtlMap::create().unwrap();
        ctl.stats.last_present_ns.store(u64::MAX / 2, Ordering::Relaxed); // never "stalled"
        Arc::new(ctl)
    }

    #[test]
    fn x11_bar_input_on_a_hidden_display() {
        let Some(d) = test_display() else {
            eprintln!("skipped: set NFUA_CAPTURE_TEST_DISPLAY=:1NN (a hidden Xvfb) to run");
            return;
        };
        let peer = Peer::new(&d);
        let _game = peer.game_window();
        let base_clients = peer.clients();
        let d2 = d.clone();
        let owner = InputOwner::spawn(move || XBarInput::connect_to(Some(&d2)).into_iter().collect::<Vec<_>>()).unwrap();
        assert_eq!(peer.clients(), base_clients, "no X connection before the bar opens");

        // Alt+Z still down when the bar opens: no grab until both are up.
        peer.fake(2, ALT_L);
        peer.fake(2, Z);
        assert_eq!(owner.open(page(), 1), Some(1));
        assert!(peer.keyboard_free(), "keys held: not grabbed yet");
        peer.fake(3, Z);
        peer.fake(3, ALT_L);
        let t0 = Instant::now();
        while peer.keyboard_free() {
            assert!(t0.elapsed() < Duration::from_secs(2), "grabbed once the keys are up");
            std::thread::sleep(Duration::from_millis(10));
        }

        // Keys, motion and clicks reach the bar, each exactly once, motion unaccelerated; the
        // focused game window gets none of it, and the X cursor does not wander.
        let home = peer.pointer();
        let _ = peer.game_presses();
        peer.tap(RIGHT);
        peer.move_by(7, -3);
        peer.move_by(5, 2);
        peer.fake(4, 1);
        peer.fake(5, 1);
        let got = wait_notes(&owner, |n| n.contains(&InputNote::Action(Action::Click)));
        assert_eq!(got.iter().filter(|n| **n == InputNote::Action(Action::Next)).count(), 1, "{got:?}");
        assert_eq!(got.iter().filter(|n| **n == InputNote::Action(Action::Click)).count(), 1, "{got:?}");
        let moved = got.iter().fold((0, 0), |a, n| match n {
            InputNote::Action(Action::Move(x, y)) => (a.0 + x, a.1 + y),
            _ => a,
        });
        assert_eq!(moved, (12, -1), "{got:?}");
        assert_eq!(peer.game_presses(), 0, "nothing reached the game while the bar is open");

        // Esc closes the bar on the input thread; keyboard back, cursor home, X connection gone.
        peer.tap(ESC);
        let got = wait_notes(&owner, |n| n.contains(&InputNote::Closed { gen: 1 }));
        assert!(got.contains(&InputNote::Closed { gen: 1 }), "{got:?}");
        let t0 = Instant::now();
        while !(peer.keyboard_free() && peer.clients() == base_clients) {
            assert!(t0.elapsed() < Duration::from_secs(2), "released and disconnected after Esc");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(peer.pointer(), home, "the cursor is back where the game left it");
        assert_eq!(peer.game_presses(), 0, "not even the Esc");
        peer.tap(RIGHT);
        assert_eq!(peer.game_presses(), 1, "keys reach the game again");

        // Alt+Z closes too.
        assert_eq!(owner.open(page(), 2), Some(1));
        peer.fake(2, ALT_L);
        peer.tap(Z);
        peer.fake(3, ALT_L);
        let got = wait_notes(&owner, |n| n.contains(&InputNote::Closed { gen: 2 }));
        assert!(got.contains(&InputNote::Closed { gen: 2 }), "{got:?}");

        // A game holding its own pointer grab: the keyboard is still taken, Esc still closes.
        let t0 = Instant::now();
        while peer.clients() != base_clients {
            assert!(t0.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(10));
        }
        let g = peer
            .c
            .grab_pointer(false, peer.root, EventMask::NO_EVENT, GrabMode::ASYNC, GrabMode::ASYNC, x11rb::NONE, x11rb::NONE, x11rb::CURRENT_TIME)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(g.status, GrabStatus::SUCCESS);
        assert_eq!(owner.open(page(), 3), Some(1));
        let t0 = Instant::now();
        while peer.keyboard_free() {
            assert!(t0.elapsed() < Duration::from_secs(2), "keyboard grabbed beside the game's pointer grab");
            std::thread::sleep(Duration::from_millis(10));
        }
        peer.tap(ESC);
        let got = wait_notes(&owner, |n| n.contains(&InputNote::Closed { gen: 3 }));
        assert!(got.contains(&InputNote::Closed { gen: 3 }), "{got:?}");
        peer.c.ungrab_pointer(x11rb::CURRENT_TIME).unwrap();
        peer.c.get_input_focus().unwrap().reply().unwrap();

        // The daemon closing it (and quitting) leaves nothing behind either.
        assert_eq!(owner.open(page(), 4), Some(1));
        let t0 = Instant::now();
        while peer.keyboard_free() {
            assert!(t0.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(owner);
        assert!(peer.keyboard_free(), "quit released the grab");
        let t0 = Instant::now();
        while peer.clients() != base_clients {
            assert!(t0.elapsed() < Duration::from_secs(2), "quit closed the X connection");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
