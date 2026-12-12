//! Plain X11 clipboard source and sink written for the tests only. They share no code with the
//! daemon, so both directions of `INCR` are checked against an independent implementation.

use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt, CreateWindowAux, EventMask, PropMode,
    Property, SelectionNotifyEvent, SelectionRequestEvent, Window, WindowClass,
    SELECTION_NOTIFY_EVENT,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

pub struct Peer {
    pub conn: RustConnection,
    pub win: Window,
}

impl Peer {
    pub fn connect(display: &str) -> Self {
        let (conn, scr) = RustConnection::connect(Some(display)).expect("connect");
        let root = conn.setup().roots[scr].root;
        let win = conn.generate_id().unwrap();
        conn.create_window(
            0,
            win,
            root,
            -50,
            -50,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .unwrap()
        .check()
        .unwrap();
        Self { conn, win }
    }

    pub fn atom(&self, name: &str) -> Atom {
        self.conn
            .intern_atom(false, name.as_bytes())
            .unwrap()
            .reply()
            .unwrap()
            .atom
    }

    pub fn name(&self, atom: Atom) -> String {
        let r = self.conn.get_atom_name(atom).unwrap().reply().unwrap();
        String::from_utf8(r.name).unwrap()
    }

    pub fn owner(&self) -> Window {
        let c = self.atom("CLIPBOARD");
        self.conn.get_selection_owner(c).unwrap().reply().unwrap().owner
    }

    pub fn claim(&self) {
        let c = self.atom("CLIPBOARD");
        self.conn
            .set_selection_owner(self.win, c, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        assert_eq!(self.owner(), self.win);
    }

    pub fn wait(&self, ms: u64) -> Option<Event> {
        self.conn.flush().unwrap();
        let dl = Instant::now() + Duration::from_millis(ms);
        loop {
            if let Some(ev) = self.conn.poll_for_event().unwrap() {
                return Some(ev);
            }
            let left = dl.saturating_duration_since(Instant::now()).as_millis();
            if left == 0 {
                return None;
            }
            let mut p = libc::pollfd {
                fd: self.conn.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            unsafe { libc::poll(&mut p, 1, left as i32) };
        }
    }

    /// Ask for `target` into `prop`. `None` = refused or never answered.
    pub fn request(&self, target: &str, prop: &str) -> Option<Atom> {
        let (c, t, p) = (self.atom("CLIPBOARD"), self.atom(target), self.atom(prop));
        self.conn.delete_property(self.win, p).unwrap();
        self.conn
            .convert_selection(self.win, c, t, p, x11rb::CURRENT_TIME)
            .unwrap();
        loop {
            if let Event::SelectionNotify(e) = self.wait(4000)? {
                if e.target == t {
                    return (e.property != x11rb::NONE).then_some(e.property);
                }
            }
        }
    }

    /// Delete-read of the receiving property: `(type, bytes)`.
    pub fn take(&self, p: Atom) -> (Atom, Vec<u8>) {
        let r = self
            .conn
            .get_property(true, self.win, p, AtomEnum::ANY, 0, u32::MAX / 4)
            .unwrap()
            .reply()
            .unwrap();
        (r.type_, r.value)
    }

    /// Collect an `INCR` transfer whose announcement was already taken.
    pub fn collect_incr(&self, p: Atom) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            match self.wait(5000).expect("INCR transfer stalled") {
                Event::PropertyNotify(e) if e.atom == p && e.state == Property::NEW_VALUE => {
                    let (kind, part) = self.take(p);
                    if kind == x11rb::NONE {
                        continue;
                    }
                    if part.is_empty() {
                        return out;
                    }
                    out.extend(part);
                }
                _ => {}
            }
        }
    }

    /// Paste: `(type name, bytes, came by INCR)`.
    pub fn paste(&self, target: &str) -> Option<(String, Vec<u8>, bool)> {
        let p = self.request(target, "TEST_SINK")?;
        // Forget the notify of the announcement itself.
        while self.conn.poll_for_event().unwrap().is_some() {}
        let (kind, data) = self.take(p);
        if self.name(kind) == "INCR" {
            return Some(("INCR".into(), self.collect_incr(p), true));
        }
        Some((self.name(kind), data, false))
    }

    pub fn targets(&self) -> Vec<String> {
        let (_, raw, _) = self.paste("TARGETS").expect("TARGETS");
        raw.as_chunks::<4>().0
            .iter()
            .map(|c| self.name(u32::from_ne_bytes(*c)))
            .collect()
    }

    /// Serve `offers` until the connection ends. Values over `chunk` bytes go by `INCR`.
    /// Targets named in `mute` are advertised and never answered.
    pub fn serve(&self, offers: &[(String, Vec<u8>)], mute: &[String], chunk: usize) {
        let incr = self.atom("INCR");
        let targets = self.atom("TARGETS");
        let list: Vec<(Atom, &Vec<u8>)> = offers.iter().map(|(t, d)| (self.atom(t), d)).collect();
        let mute: Vec<Atom> = mute.iter().map(|m| self.atom(m)).collect();
        let mut running: HashMap<(Window, Atom), (Atom, &[u8])> = HashMap::new();
        let reply = |req: &SelectionRequestEvent, property: Atom| {
            let ev = SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: req.time,
                requestor: req.requestor,
                selection: req.selection,
                target: req.target,
                property,
            };
            self.conn
                .send_event(false, req.requestor, EventMask::NO_EVENT, ev)
                .unwrap();
        };
        loop {
            match self.wait(60_000) {
                Some(Event::SelectionRequest(req)) => {
                    if mute.contains(&req.target) {
                        continue;
                    }
                    if req.target == targets {
                        let mut all: Vec<Atom> = vec![targets];
                        all.extend(list.iter().map(|(a, _)| *a));
                        all.extend(&mute);
                        self.conn
                            .change_property32(
                                PropMode::REPLACE,
                                req.requestor,
                                req.property,
                                AtomEnum::ATOM,
                                &all,
                            )
                            .unwrap();
                        reply(&req, req.property);
                        continue;
                    }
                    let Some((_, data)) = list.iter().find(|(a, _)| *a == req.target) else {
                        reply(&req, x11rb::NONE);
                        continue;
                    };
                    if data.len() > chunk {
                        self.conn
                            .change_window_attributes(
                                req.requestor,
                                &ChangeWindowAttributesAux::new()
                                    .event_mask(EventMask::PROPERTY_CHANGE),
                            )
                            .unwrap();
                        self.conn
                            .change_property32(
                                PropMode::REPLACE,
                                req.requestor,
                                req.property,
                                incr,
                                &[data.len() as u32],
                            )
                            .unwrap();
                        running.insert((req.requestor, req.property), (req.target, &data[..]));
                    } else {
                        self.conn
                            .change_property8(
                                PropMode::REPLACE,
                                req.requestor,
                                req.property,
                                req.target,
                                data,
                            )
                            .unwrap();
                    }
                    reply(&req, req.property);
                }
                Some(Event::PropertyNotify(e)) if e.state == Property::DELETE => {
                    let key = (e.window, e.atom);
                    if let Some((kind, rest)) = running.get_mut(&key) {
                        let (now, later) = rest.split_at(rest.len().min(chunk));
                        self.conn
                            .change_property8(PropMode::REPLACE, e.window, e.atom, *kind, now)
                            .unwrap();
                        *rest = later;
                        if now.is_empty() {
                            running.remove(&key);
                        }
                    }
                }
                Some(_) => {}
                None => return,
            }
        }
    }
}
