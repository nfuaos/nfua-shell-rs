//! Keys that a fullscreen program keeps for itself.
//!
//! Games can hold the whole keyboard, and then no passive grab ever fires. Raw XInput2 events still
//! reach the root window. A press that also arrives as an ordinary key event is dropped here, so
//! everything behind [`RawKeys::next_event`] sees each press exactly once.

use std::collections::VecDeque;
use x11rb::connection::Connection;
use x11rb::errors::ConnectionError;
use x11rb::protocol::xinput::{self, XIEventMask};
use x11rb::protocol::xproto::{ConnectionExt as _, KeyPressEvent, Window, KEY_PRESS_EVENT};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

const XI_ALL_MASTER_DEVICES: u16 = 1;

#[derive(Debug, Default)]
pub struct RawKeys {
    /// Raw presses whose ordinary event may still be queued behind them.
    waiting: VecDeque<KeyPressEvent>,
    /// The event returned last was one of them.
    from_raw: bool,
    /// One event already pulled out of the connection by [`Self::has_queued`].
    stashed: Option<Event>,
}

impl RawKeys {
    /// Watch raw key presses. `false`: the server is too old (before XInput 2.1 grabs hide them).
    pub fn watch(conn: &RustConnection, root: Window) -> bool {
        let version = xinput::xi_query_version(conn, 2, 2).ok().and_then(|c| c.reply().ok());
        if version.is_none_or(|v| (v.major_version, v.minor_version) < (2, 1)) {
            return false;
        }
        let mask = xinput::EventMask {
            deviceid: XI_ALL_MASTER_DEVICES,
            mask: vec![XIEventMask::RAW_KEY_PRESS],
        };
        xinput::xi_select_events(conn, root, &[mask]).is_ok_and(|c| c.check().is_ok())
    }

    /// Remember a raw press when the modifiers held with it are `wanted`.
    ///
    /// The server queues both events of one press together, so this round trip also guarantees that
    /// the ordinary one, if there is any, has arrived before [`Self::next_event`] runs dry.
    pub fn press(&mut self, conn: &RustConnection, root: Window, code: u32, time: u32, wanted: impl Fn(u16) -> bool) {
        let Ok(detail) = u8::try_from(code) else { return };
        let Some(p) = conn.query_pointer(root).ok().and_then(|c| c.reply().ok()) else { return };
        if !wanted(p.mask.into()) {
            return;
        }
        self.waiting.push_back(KeyPressEvent {
            response_type: KEY_PRESS_EVENT,
            detail,
            sequence: 0,
            time,
            root,
            event: root,
            child: p.child,
            root_x: p.root_x,
            root_y: p.root_y,
            event_x: p.root_x,
            event_y: p.root_y,
            state: p.mask,
            same_screen: true,
        });
    }

    /// Whether the event returned last was a press only seen as a raw event.
    pub fn is_from_raw(&self) -> bool {
        self.from_raw
    }

    fn seen(&mut self, code: u8, time: u32) {
        self.waiting.retain(|k| (k.detail, k.time) != (code, time));
    }

    /// Whether an event is already waiting in memory (read from the socket during some reply
    /// wait). `poll(2)` on the X socket never wakes for those, so the main loop must not sleep
    /// while this is true or e.g. a desktop-count change stays unpainted until the next wakeup.
    pub fn has_queued(&mut self, conn: &RustConnection) -> bool {
        if self.stashed.is_none() {
            self.stashed = conn.poll_for_event().ok().flatten();
        }
        self.stashed.is_some() || !self.waiting.is_empty()
    }

    /// Next event; raw presses nobody else delivered come last, as ordinary key presses.
    pub fn next_event(&mut self, conn: &RustConnection) -> Result<Option<Event>, ConnectionError> {
        let ev = match self.stashed.take() {
            Some(ev) => Some(ev),
            None => conn.poll_for_event()?,
        };
        self.from_raw = ev.is_none() && !self.waiting.is_empty();
        if let Some(Event::KeyPress(k)) = &ev {
            self.seen(k.detail, k.time);
        }
        Ok(ev.or_else(|| self.waiting.pop_front().map(Event::KeyPress)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_press_that_arrived_normally_is_not_repeated() {
        let key = |detail, time| KeyPressEvent {
            response_type: KEY_PRESS_EVENT,
            detail,
            sequence: 0,
            time,
            root: 1,
            event: 1,
            child: 0,
            root_x: 0,
            root_y: 0,
            event_x: 0,
            event_y: 0,
            state: 8u16.into(),
            same_screen: true,
        };
        let mut raw = RawKeys { waiting: [key(23, 100), key(23, 180), key(9, 180)].into(), ..RawKeys::default() };
        raw.seen(23, 180);
        let left: Vec<_> = raw.waiting.iter().map(|k| (k.detail, k.time)).collect();
        assert_eq!(left, [(23, 100), (9, 180)]);
    }

    /// QA regression (Task View strip stayed stale after closing a desktop): an event read into
    /// memory during a reply wait never makes the X socket readable, so the loop must ask
    /// [`RawKeys::has_queued`] before sleeping in `poll(2)`.
    #[test]
    fn an_event_buffered_during_a_reply_wait_is_reported_as_queued() {
        use std::path::Path;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};
        use x11rb::protocol::xproto::{ChangeWindowAttributesAux, EventMask, PropMode};
        use x11rb::wrapper::ConnectionExt as _;

        // `NFUA_ALTTAB_TEST_DISPLAY=N` pins the private Xvfb to one display number (>= 100) so
        // parallel runs can each be given their own; default range :245..:249.
        let mut range = match std::env::var("NFUA_ALTTAB_TEST_DISPLAY").ok().and_then(|v| v.trim().parse::<u32>().ok()) {
            Some(n) if n >= 100 => n..=n,
            _ => 245..=249,
        };
        let Some(n) = range.find(|d| {
            !Path::new(&format!("/tmp/.X{d}-lock")).exists()
                && !Path::new(&format!("/tmp/.X11-unix/X{d}")).exists()
        }) else {
            panic!("no free test display (NFUA_ALTTAB_TEST_DISPLAY or :245..:249)");
        };
        let disp = format!(":{n}");
        let Ok(mut xvfb) = Command::new("Xvfb")
            .args([disp.as_str(), "-screen", "0", "320x240x24", "-nolisten", "tcp"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            eprintln!("Xvfb not installed: skipped");
            return;
        };
        struct Kill(std::process::Child);
        impl Drop for Kill {
            fn drop(&mut self) {
                // SIGTERM first so Xvfb removes its own lock file and socket; SIGKILL leaves
                // both behind and the display number then looks busy to every later run.
                if let Ok(pid) = i32::try_from(self.0.id()) {
                    unsafe { libc::kill(pid, libc::SIGTERM) };
                    let end = Instant::now() + Duration::from_secs(3);
                    while Instant::now() < end {
                        if let Ok(Some(_)) = self.0.try_wait() {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !Path::new(&format!("/tmp/.X11-unix/X{n}")).exists() && Instant::now() < deadline {
            if let Ok(Some(_)) = xvfb.try_wait() {
                panic!("Xvfb {disp} exited");
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let _guard = Kill(xvfb);

        let (watcher, scr) = RustConnection::connect(Some(&disp)).expect("watcher");
        let root = watcher.setup().roots[scr].root;
        watcher
            .change_window_attributes(root, &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE))
            .unwrap()
            .check()
            .unwrap();
        let (wm, _) = RustConnection::connect(Some(&disp)).expect("second client");
        let atom = wm.intern_atom(false, b"_NET_NUMBER_OF_DESKTOPS").unwrap().reply().unwrap().atom;
        wm.change_property32(PropMode::REPLACE, root, atom, x11rb::protocol::xproto::AtomEnum::CARDINAL, &[3])
            .unwrap();
        wm.get_input_focus().unwrap().reply().unwrap(); // the event is generated by now

        // A reply wait on the watcher pulls the PropertyNotify off the socket into memory.
        watcher.get_input_focus().unwrap().reply().unwrap();
        let mut pfd = libc::pollfd { fd: std::os::fd::AsRawFd::as_raw_fd(watcher.stream()), events: libc::POLLIN, revents: 0 };
        let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
        assert_eq!(ready, 0, "the socket looks idle although an event is pending: the trap");

        let mut raw = RawKeys::default();
        assert!(raw.has_queued(&watcher), "has_queued must see the buffered event");
        assert!(raw.has_queued(&watcher), "asking twice keeps it");
        match raw.next_event(&watcher).unwrap() {
            Some(Event::PropertyNotify(pn)) => assert_eq!(pn.atom, atom),
            other => panic!("expected the PropertyNotify, got {other:?}"),
        }
        assert!(!raw.has_queued(&watcher));
        assert!(raw.next_event(&watcher).unwrap().is_none());
    }
}
