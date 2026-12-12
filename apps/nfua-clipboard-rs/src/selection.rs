//! X11 `CLIPBOARD` engine of the clipboard daemon.
//!
//! The shared toolkit manager moves one property per transfer and knows one payload shape. The
//! daemon needs more, because it has to stand in for any application that went away:
//! - raw bytes for any number of targets, served back unchanged
//! - ICCCM `INCR` in both directions (reading from owners, serving to requestors)
//! - `TARGETS`, `TIMESTAMP` and `MULTIPLE`
//! - no event is lost while a read waits: everything unrelated is queued for the main loop
//! - a read stops the moment `CLIPBOARD` changes hands, so data of a new owner (which may be a
//!   password manager) is never taken for data of the old one

use std::collections::{HashMap, HashSet, VecDeque};
use std::os::fd::AsRawFd;
use std::rc::Rc;
use std::time::{Duration, Instant};

use nfua_common_rs::clipboard::format_gnome_copied_files;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt, EventMask, PropMode, Property,
    PropertyNotifyEvent, SelectionClearEvent, SelectionNotifyEvent, SelectionRequestEvent, Window,
    SELECTION_NOTIFY_EVENT,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::store::{parse_file_urls, strip_html_plain};

/// Payloads above this size are served with `INCR`.
pub const INCR_THRESHOLD: usize = 256 << 10;
/// Bytes per `INCR` step.
pub const INCR_CHUNK: usize = 256 << 10;
/// A requestor that takes nothing for this long has given up.
const OUTGOING_STALL: Duration = Duration::from_secs(30);
const MAX_OUTGOING: usize = 32;
/// Inbox properties of abandoned `INCR` transfers: emptied until the owner is done.
const INBOX_SLOTS: usize = 16;
/// Upper bound on unrelated X11 events queued while waiting on a selection owner.
pub const MAX_DEFERRED_EVENTS: usize = 4096;

pub const M_TEXT: &str = "text/plain";
pub const M_HTML: &str = "text/html";
pub const M_URIS: &str = "text/uri-list";
pub const M_GNOME: &str = "x-special/gnome-copied-files";
pub const M_KDE_CUT: &str = "application/x-kde-cutselection";

/// Names a UTF-8 text payload is offered under, with the property type of the answer.
const TEXT_TARGETS: [(&str, &str); 5] = [
    ("UTF8_STRING", "UTF8_STRING"),
    ("text/plain;charset=utf-8", "text/plain;charset=utf-8"),
    ("text/plain", "text/plain"),
    ("TEXT", "UTF8_STRING"),
    ("STRING", "STRING"),
];

/// How long and how much one read may take.
#[derive(Debug, Clone, Copy)]
pub struct ReadLimits {
    /// Wait for the owner's first answer.
    pub first: Duration,
    /// Longest pause between two `INCR` steps.
    pub stall: Duration,
    /// Longest whole transfer.
    pub total: Duration,
    /// Largest accepted payload.
    pub cap: usize,
}

impl ReadLimits {
    pub fn new(first_ms: u64, total_ms: u64, cap: usize) -> Self {
        Self {
            first: Duration::from_millis(first_ms),
            stall: Duration::from_millis(1500.min(total_ms)),
            total: Duration::from_millis(total_ms),
            cap,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadOutcome {
    Data(Vec<u8>),
    /// The owner does not provide this target.
    Refused,
    Timeout,
    TooLarge,
    /// `CLIPBOARD` changed hands during the read (the event is queued for the main loop).
    Superseded,
}

impl ReadOutcome {
    pub fn data(self) -> Option<Vec<u8>> {
        match self {
            Self::Data(d) => Some(d),
            _ => None,
        }
    }
}

/// One advertised target: `(target name, property type name, bytes)`.
pub type Offer = (String, String, Rc<Vec<u8>>);

/// Turn stored formats into everything that is advertised for them. Stored bytes are offered
/// unchanged; for file lists the companion formats file managers look for are added when the
/// source did not provide them.
pub fn build_offers(formats: Vec<(String, Vec<u8>)>, is_files: bool, cut: bool) -> Vec<Offer> {
    let mut fmts: Vec<(String, Rc<Vec<u8>>)> =
        formats.into_iter().map(|(m, d)| (m, Rc::new(d))).collect();
    let find = |fmts: &[(String, Rc<Vec<u8>>)], mime: &str| {
        fmts.iter().find(|(m, _)| m == mime).map(|(_, d)| d.clone())
    };
    let add = |fmts: &mut Vec<(String, Rc<Vec<u8>>)>, mime: &str, data: Vec<u8>| {
        fmts.push((mime.to_string(), Rc::new(data)));
    };
    if is_files {
        if let Some(uris) = find(&fmts, M_URIS) {
            if find(&fmts, M_GNOME).is_none() {
                let s = format_gnome_copied_files(&String::from_utf8_lossy(&uris), cut);
                add(&mut fmts, M_GNOME, s.into_bytes());
            }
            if find(&fmts, M_KDE_CUT).is_none() {
                add(&mut fmts, M_KDE_CUT, if cut { b"1" } else { b"0" }.to_vec());
            }
            if find(&fmts, M_TEXT).is_none() {
                if let Some(paths) = parse_file_urls(&uris) {
                    add(&mut fmts, M_TEXT, paths.join("\n").into_bytes());
                }
            }
        }
    } else if find(&fmts, M_TEXT).is_none() && !fmts.iter().any(|(m, _)| m.starts_with("image/")) {
        if let Some(html) = find(&fmts, M_HTML) {
            let plain = strip_html_plain(&String::from_utf8_lossy(&html));
            add(&mut fmts, M_TEXT, plain.into_bytes());
        }
    }
    let mut out = Vec::new();
    for (mime, data) in fmts {
        if mime == M_TEXT {
            for (target, kind) in TEXT_TARGETS {
                out.push((target.to_string(), kind.to_string(), data.clone()));
            }
        } else {
            out.push((mime.clone(), mime, data));
        }
    }
    out
}

/// Text of an owner that only provides `STRING` is Latin-1 by the book and often UTF-8 in practice.
pub fn decode_text(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => bytes.iter().map(|&b| b as char).collect(),
    }
}

/// Rebuild a `text/uri-list` from `x-special/gnome-copied-files` (`copy\nfile://…`).
pub fn uris_from_gnome(raw: &[u8]) -> Option<Vec<u8>> {
    let text = String::from_utf8_lossy(raw);
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    if !matches!(lines.next(), Some("copy" | "cut")) {
        return None;
    }
    let out: String = lines.map(|l| format!("{l}\r\n")).collect();
    (!out.is_empty()).then(|| out.into_bytes())
}

struct Atoms {
    targets: Atom,
    multiple: Atom,
    timestamp: Atom,
    atom_pair: Atom,
    incr: Atom,
}

struct Outgoing {
    requestor: Window,
    property: Atom,
    kind: Atom,
    data: Rc<Vec<u8>>,
    offset: usize,
    /// Our event mask on the requestor before the transfer.
    old_mask: EventMask,
    last: Instant,
}

struct Inbox {
    property: Atom,
    used: u64,
}

pub struct Selection {
    pub clipboard: Atom,
    win: Window,
    atoms: Atoms,
    names: HashMap<String, Atom>,
    payload: Vec<(Atom, Atom, Rc<Vec<u8>>)>,
    owned_since: u32,
    outgoing: Vec<Outgoing>,
    inbox: Vec<Inbox>,
    inbox_tick: u64,
    /// Inbox properties of abandoned `INCR` transfers: emptied until the owner is done.
    draining: HashSet<Atom>,
    deferred: VecDeque<Event>,
    max_property: usize,
    /// The owner change a capture is reading for (`owner`, `selection_timestamp`): its own
    /// XFixes notice is not a change of hands.
    expected: Option<(Window, u32)>,
}

impl Selection {
    /// `win` must be selected for `PROPERTY_CHANGE`.
    pub fn new(conn: &RustConnection, win: Window) -> Result<Self, String> {
        let intern = |name: &str| -> Result<Atom, String> {
            conn.intern_atom(false, name.as_bytes())
                .map_err(|e| format!("{e}"))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("{e}"))
        };
        let mut inbox = Vec::with_capacity(INBOX_SLOTS);
        for n in 0..INBOX_SLOTS {
            inbox.push(Inbox {
                property: intern(&format!("NFUA_CLIPBOARD_INBOX_{n}"))?,
                used: 0,
            });
        }
        Ok(Self {
            clipboard: intern("CLIPBOARD")?,
            win,
            atoms: Atoms {
                targets: intern("TARGETS")?,
                multiple: intern("MULTIPLE")?,
                timestamp: intern("TIMESTAMP")?,
                atom_pair: intern("ATOM_PAIR")?,
                incr: intern("INCR")?,
            },
            names: HashMap::new(),
            payload: Vec::new(),
            owned_since: 0,
            outgoing: Vec::new(),
            inbox,
            inbox_tick: 0,
            draining: HashSet::new(),
            deferred: VecDeque::new(),
            max_property: conn.maximum_request_bytes().saturating_sub(256).max(4096),
            expected: None,
        })
    }

    pub fn atom(&mut self, conn: &RustConnection, name: &str) -> Atom {
        if name == "STRING" {
            return AtomEnum::STRING.into();
        }
        if let Some(&a) = self.names.get(name) {
            return a;
        }
        let a = conn
            .intern_atom(false, name.as_bytes())
            .ok()
            .and_then(|c| c.reply().ok())
            .map_or(x11rb::NONE, |r| r.atom);
        if a != x11rb::NONE {
            self.names.insert(name.to_string(), a);
        }
        a
    }

    // -- events -----------------------------------------------------------------------------

    /// Next event for the main loop: queued ones first. Transfers are handled on the way.
    pub fn next_event(&mut self, conn: &RustConnection) -> Option<Event> {
        loop {
            let ev = match self.deferred.pop_front() {
                Some(ev) => ev,
                None => conn.poll_for_event().ok().flatten()?,
            };
            if let Some(ev) = self.filter_transfer_event(conn, ev) {
                return Some(ev);
            }
        }
    }

    /// Queue what already arrived; true when the main loop must not go to sleep. Replies read
    /// since the last event may have pulled events off the socket.
    pub fn stash_pending(&mut self, conn: &RustConnection) -> bool {
        while let Ok(Some(ev)) = conn.poll_for_event() {
            self.push_deferred(ev);
        }
        !self.deferred.is_empty()
    }

    fn push_deferred(&mut self, ev: Event) {
        if self.deferred.len() < MAX_DEFERRED_EVENTS {
            self.deferred.push_back(ev);
            return;
        }
        let is_sel = matches!(
            &ev,
            Event::XfixesSelectionNotify(n) if n.selection == self.clipboard
        );
        if is_sel {
            if let Some(pos) = self.deferred.iter().position(|e| {
                !matches!(e, Event::XfixesSelectionNotify(n) if n.selection == self.clipboard)
            }) {
                self.deferred.remove(pos);
                self.deferred.push_back(ev);
            }
        }
    }

    /// True when a newer `CLIPBOARD` change is already waiting.
    pub fn change_pending(&mut self, conn: &RustConnection) -> bool {
        self.stash_pending(conn);
        let sel = self.clipboard;
        self.deferred
            .iter()
            .any(|e| matches!(e, Event::XfixesSelectionNotify(n) if n.selection == sel))
    }

    /// Milliseconds the main loop may sleep (`-1` = no transfer running).
    pub fn poll_timeout_ms(&self) -> i32 {
        if self.outgoing.is_empty() {
            -1
        } else {
            2000
        }
    }

    /// Forget transfers whose requestor stopped reading.
    pub fn expire(&mut self, conn: &RustConnection) {
        while let Some(i) = self
            .outgoing
            .iter()
            .position(|o| o.last.elapsed() > OUTGOING_STALL)
        {
            self.finish_outgoing(conn, i);
        }
    }

    /// Consume events that belong to a running or abandoned transfer.
    fn filter_transfer_event(&mut self, conn: &RustConnection, ev: Event) -> Option<Event> {
        match ev {
            Event::PropertyNotify(e) if e.window == self.win && self.is_inbox(e.atom) => {
                if e.state == Property::NEW_VALUE && self.draining.contains(&e.atom) {
                    self.drain(conn, e.atom);
                }
                None
            }
            Event::PropertyNotify(e) if self.continue_outgoing(conn, &e) => None,
            Event::SelectionNotify(e) if e.requestor == self.win => {
                // Answer to a read that already gave up.
                if self.is_inbox(e.property) {
                    self.drain(conn, e.property);
                }
                None
            }
            other => Some(other),
        }
    }

    fn is_inbox(&self, property: Atom) -> bool {
        self.inbox.iter().any(|s| s.property == property)
    }

    /// Throw away one value of an abandoned transfer, so that its owner can finish.
    fn drain(&mut self, conn: &RustConnection, property: Atom) {
        let Some(rep) = conn
            .get_property(true, self.win, property, AtomEnum::ANY, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return;
        };
        if rep.bytes_after > 0 {
            let _ = conn.delete_property(self.win, property);
        }
        if rep.type_ == self.atoms.incr {
            self.draining.insert(property);
        } else if rep.type_ != x11rb::NONE && rep.value.is_empty() {
            self.draining.remove(&property);
        }
    }

    fn wait_event(&self, conn: &RustConnection, deadline: Instant) -> Option<Event> {
        let _ = conn.flush();
        loop {
            if Instant::now() >= deadline {
                return None;
            }
            match conn.poll_for_event() {
                Ok(Some(ev)) => return Some(ev),
                Ok(None) => {}
                Err(_) => return None,
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let mut pfd = libc::pollfd {
                fd: conn.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            unsafe {
                libc::poll(&mut pfd, 1, left.as_millis().clamp(1, 10_000) as libc::c_int);
            }
        }
    }

    // -- reading ----------------------------------------------------------------------------

    /// Read one target of `CLIPBOARD` from its owner.
    pub fn read(&mut self, conn: &RustConnection, target: Atom, lim: ReadLimits) -> ReadOutcome {
        let start = Instant::now();
        let hard = start + lim.total;
        self.inbox_tick += 1;
        let tick = self.inbox_tick;
        let draining = &self.draining;
        let Some(slot) = self
            .inbox
            .iter_mut()
            .min_by_key(|s| (draining.contains(&s.property), s.used))
        else {
            return ReadOutcome::Timeout;
        };
        slot.used = tick;
        let property = slot.property;
        self.draining.remove(&property);
        let _ = conn.delete_property(self.win, property);
        if conn
            .convert_selection(self.win, self.clipboard, target, property, x11rb::CURRENT_TIME)
            .is_err()
        {
            return ReadOutcome::Timeout;
        }

        let first = (start + lim.first).min(hard);
        loop {
            if Instant::now() >= first {
                return ReadOutcome::Timeout;
            }
            let Some(ev) = self.wait_event(conn, first) else {
                return ReadOutcome::Timeout;
            };
            match ev {
                Event::SelectionNotify(e)
                    if e.requestor == self.win
                        && e.selection == self.clipboard
                        && e.target == target
                        && (e.property == property || e.property == x11rb::NONE) =>
                {
                    if e.property == x11rb::NONE {
                        return ReadOutcome::Refused;
                    }
                    break;
                }
                other => {
                    if self.sort_event_during_read(conn, other) {
                        return ReadOutcome::Superseded;
                    }
                }
            }
            if Instant::now() >= first {
                return ReadOutcome::Timeout;
            }
        }

        // Peek first: deleting an INCR property is what starts the transfer.
        let Some(head) = conn
            .get_property(false, self.win, property, AtomEnum::ANY, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return ReadOutcome::Timeout;
        };
        if head.type_ != self.atoms.incr {
            let size = head.value.len() + head.bytes_after as usize;
            if size > lim.cap {
                let _ = conn.delete_property(self.win, property);
                return ReadOutcome::TooLarge;
            }
            return match self.take_property_bounded(conn, property, lim.cap) {
                TakePropOutcome::Ok(_, data) => ReadOutcome::Data(data),
                TakePropOutcome::TooLarge => ReadOutcome::TooLarge,
                TakePropOutcome::Err => ReadOutcome::Timeout,
            };
        }
        let hint = head
            .value32()
            .and_then(|mut v| v.next())
            .unwrap_or(0) as usize;
        if hint > lim.cap {
            // Never started: the owner drops it by its own timeout.
            return ReadOutcome::TooLarge;
        }

        let mut data = Vec::with_capacity(hint);
        let _ = conn.delete_property(self.win, property);
        let mut last_progress = Instant::now();
        loop {
            let dl = (last_progress + lim.stall).min(hard);
            if Instant::now() >= dl {
                self.draining.insert(property);
                self.drain(conn, property);
                return ReadOutcome::Timeout;
            }
            let Some(ev) = self.wait_event(conn, dl) else {
                self.draining.insert(property);
                // The owner may have written the next step just now.
                self.drain(conn, property);
                return ReadOutcome::Timeout;
            };
            match ev {
                Event::PropertyNotify(e) if e.window == self.win && e.atom == property => {
                    if e.state == Property::NEW_VALUE {
                        let rem = lim.cap.saturating_sub(data.len());
                        match self.take_property_bounded(conn, property, rem) {
                            TakePropOutcome::TooLarge => {
                                self.draining.insert(property);
                                return ReadOutcome::TooLarge;
                            }
                            TakePropOutcome::Ok(kind, chunk) => {
                                if kind != x11rb::NONE {
                                    if chunk.is_empty() {
                                        return ReadOutcome::Data(data);
                                    }
                                    if data.len() + chunk.len() > lim.cap {
                                        self.draining.insert(property);
                                        return ReadOutcome::TooLarge;
                                    }
                                    data.extend_from_slice(&chunk);
                                    last_progress = Instant::now();
                                }
                            }
                            TakePropOutcome::Err => {}
                        }
                    }
                }
                other => {
                    if self.sort_event_during_read(conn, other) {
                        self.draining.insert(property);
                        self.drain(conn, property);
                        return ReadOutcome::Superseded;
                    }
                }
            }
            let next_dl = (last_progress + lim.stall).min(hard);
            if Instant::now() >= next_dl {
                self.draining.insert(property);
                self.drain(conn, property);
                return ReadOutcome::Timeout;
            }
        }
    }

    /// Returns true when `CLIPBOARD` changed hands.
    fn sort_event_during_read(&mut self, conn: &RustConnection, ev: Event) -> bool {
        if let Event::SelectionRequest(req) = &ev {
            self.handle_request(conn, req);
            return false;
        }
        let Some(ev) = self.filter_transfer_event(conn, ev) else {
            return false;
        };
        let changed = matches!(
            &ev,
            Event::XfixesSelectionNotify(n) if n.selection == self.clipboard
                && self.expected != Some((n.owner, n.selection_timestamp))
        );
        self.push_deferred(ev);
        changed
    }

    /// Reads from now on belong to this owner change (see [`Self::read`]: any other change of
    /// hands ends them as `Superseded`).
    pub fn expect_owner(&mut self, owner: Option<(Window, u32)>) {
        self.expected = owner;
    }

    /// Drop every queued event: a reader-only connection has no use for old ones. Steps of
    /// abandoned `INCR` transfers are still drained on the way, so their owners can finish.
    pub fn discard_pending(&mut self, conn: &RustConnection) {
        while self.next_event(conn).is_some() {}
    }

    /// Read and delete a property in one bounded `GetProperty` request (`cap/4 + 1` 32-bit words).
    fn take_property_bounded(
        &self,
        conn: &RustConnection,
        property: Atom,
        max_bytes: usize,
    ) -> TakePropOutcome {
        let cap_words = cap_words_for_bytes(max_bytes);
        let Ok(cookie) = conn.get_property(true, self.win, property, AtomEnum::ANY, 0, cap_words) else {
            return TakePropOutcome::Err;
        };
        let Ok(rep) = cookie.reply() else {
            return TakePropOutcome::Err;
        };
        if rep.bytes_after > 0 || rep.value.len() > max_bytes {
            let _ = conn.delete_property(self.win, property);
            return TakePropOutcome::TooLarge;
        }
        TakePropOutcome::Ok(rep.type_, rep.value)
    }

    // -- owning -----------------------------------------------------------------------------

    /// Take `CLIPBOARD` and offer `offers`.
    pub fn own(&mut self, conn: &RustConnection, offers: Vec<Offer>, time: u32) -> bool {
        if offers.is_empty() {
            return false;
        }
        let mut payload = Vec::with_capacity(offers.len());
        for (target, kind, data) in offers {
            let (t, k) = (self.atom(conn, &target), self.atom(conn, &kind));
            if t != x11rb::NONE && k != x11rb::NONE {
                payload.push((t, k, data));
            }
        }
        let _ = conn.set_selection_owner(self.win, self.clipboard, time);
        if self.current_owner(conn) != Some(self.win) {
            return false;
        }
        self.payload = payload;
        self.owned_since = time;
        true
    }

    pub fn own_text(&mut self, conn: &RustConnection, text: String) -> bool {
        let offers = build_offers(vec![(M_TEXT.into(), text.into_bytes())], false, false);
        self.own(conn, offers, x11rb::CURRENT_TIME)
    }

    /// Read plain UTF-8 text from `CLIPBOARD` (fast-pathing self-owned payload).
    pub fn read_text_sync(&mut self, conn: &RustConnection) -> Option<String> {
        let utf8 = self.atom(conn, "UTF8_STRING");
        let string_atom = Atom::from(AtomEnum::STRING);
        if self.current_owner(conn) == Some(self.win) {
            for &(target, _, ref data) in &self.payload {
                if target == utf8 || target == string_atom {
                    return Some(decode_text(data));
                }
            }
            return None;
        }
        let lim = ReadLimits::new(120, 200, 16 * 1024);
        if let Some(bytes) = self.read(conn, utf8, lim).data() {
            return Some(decode_text(&bytes));
        }
        self.read(conn, string_atom, lim)
            .data()
            .map(|bytes| decode_text(&bytes))
    }

    /// Our own ownership change came back with the real server time.
    pub fn note_owned_since(&mut self, time: u32) {
        self.owned_since = time;
    }

    pub fn current_owner(&self, conn: &RustConnection) -> Option<Window> {
        conn.get_selection_owner(self.clipboard)
            .ok()?
            .reply()
            .ok()
            .map(|r| r.owner)
    }

    /// Another client took `CLIPBOARD`. An old event must not drop a payload that was claimed
    /// again since. Running transfers keep their data.
    pub fn handle_clear(&mut self, conn: &RustConnection, ev: &SelectionClearEvent) {
        if ev.selection == self.clipboard && self.current_owner(conn) != Some(self.win) {
            self.payload.clear();
            self.owned_since = 0;
        }
    }

    pub fn handle_request(&mut self, conn: &RustConnection, req: &SelectionRequestEvent) {
        // Obsolete clients send no property: the target name is used then.
        let property = if req.property == x11rb::NONE {
            req.target
        } else {
            req.property
        };
        let ok = req.selection == self.clipboard
            && !self.payload.is_empty()
            && if req.target == self.atoms.multiple {
                self.convert_multiple(conn, req.requestor, property)
            } else {
                self.convert(conn, req.requestor, req.target, property)
            };
        let notify = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: req.time,
            requestor: req.requestor,
            selection: req.selection,
            target: req.target,
            property: if ok { property } else { x11rb::NONE },
        };
        let _ = conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify);
        let _ = conn.flush();
    }

    fn convert_multiple(&mut self, conn: &RustConnection, requestor: Window, prop: Atom) -> bool {
        let Some(rep) = conn
            .get_property(false, requestor, prop, AtomEnum::ANY, 0, 512)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return false;
        };
        let Some(mut list) = rep.value32().map(Iterator::collect::<Vec<u32>>) else {
            return false;
        };
        for pair in list.as_chunks_mut::<2>().0 {
            if pair[0] == self.atoms.multiple
                || pair[1] == x11rb::NONE
                || !self.convert(conn, requestor, pair[0], pair[1])
            {
                pair[1] = x11rb::NONE;
            }
        }
        conn.change_property32(PropMode::REPLACE, requestor, prop, self.atoms.atom_pair, &list)
            .is_ok()
    }

    fn convert(&mut self, conn: &RustConnection, req: Window, target: Atom, prop: Atom) -> bool {
        if target == self.atoms.targets {
            let mut list = vec![self.atoms.targets, self.atoms.multiple];
            if self.owned_since != 0 {
                list.push(self.atoms.timestamp);
            }
            list.extend(self.payload.iter().map(|(t, _, _)| *t));
            return conn
                .change_property32(PropMode::REPLACE, req, prop, AtomEnum::ATOM, &list)
                .is_ok();
        }
        if target == self.atoms.timestamp {
            return self.owned_since != 0
                && conn
                    .change_property32(
                        PropMode::REPLACE,
                        req,
                        prop,
                        AtomEnum::INTEGER,
                        &[self.owned_since],
                    )
                    .is_ok();
        }
        let Some((kind, data)) = self
            .payload
            .iter()
            .find(|(t, _, _)| *t == target)
            .map(|(_, k, d)| (*k, d.clone()))
        else {
            return false;
        };
        if data.len() <= INCR_THRESHOLD.min(self.max_property) {
            return conn
                .change_property8(PropMode::REPLACE, req, prop, kind, &data)
                .is_ok();
        }
        if reads_whole_properties(conn, prop) {
            // Built up before the answer is sent, so the reader sees one complete value.
            let mut mode = PropMode::REPLACE;
            for part in data.chunks(self.max_property.min(4 << 20)) {
                if conn.change_property8(mode, req, prop, kind, part).is_err() {
                    return false;
                }
                mode = PropMode::APPEND;
            }
            return true;
        }
        self.start_incr(conn, req, prop, kind, data)
    }

    fn start_incr(
        &mut self,
        conn: &RustConnection,
        requestor: Window,
        property: Atom,
        kind: Atom,
        data: Rc<Vec<u8>>,
    ) -> bool {
        // A repeated request restarts its transfer.
        if let Some(i) = self
            .outgoing
            .iter()
            .position(|o| o.requestor == requestor && o.property == property)
        {
            self.finish_outgoing(conn, i);
        }
        if self.outgoing.len() >= MAX_OUTGOING {
            return false;
        }
        let Some(attrs) = conn
            .get_window_attributes(requestor)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return false;
        };
        let old_mask = self
            .outgoing
            .iter()
            .find(|o| o.requestor == requestor)
            .map_or(attrs.your_event_mask, |o| o.old_mask);
        let watched = conn.change_window_attributes(
            requestor,
            &ChangeWindowAttributesAux::new()
                .event_mask(attrs.your_event_mask | EventMask::PROPERTY_CHANGE),
        );
        let size = [u32::try_from(data.len()).unwrap_or(u32::MAX)];
        if watched.is_err()
            || conn
                .change_property32(PropMode::REPLACE, requestor, property, self.atoms.incr, &size)
                .is_err()
        {
            return false;
        }
        self.outgoing.push(Outgoing {
            requestor,
            property,
            kind,
            data,
            offset: 0,
            old_mask,
            last: Instant::now(),
        });
        true
    }

    /// The requestor deleted the property: write the next step (an empty one ends the transfer).
    fn continue_outgoing(&mut self, conn: &RustConnection, ev: &PropertyNotifyEvent) -> bool {
        let Some(i) = self
            .outgoing
            .iter()
            .position(|o| o.requestor == ev.window && o.property == ev.atom)
        else {
            return false;
        };
        if ev.state != Property::DELETE {
            return true;
        }
        let chunk = INCR_CHUNK.min(self.max_property);
        let o = &mut self.outgoing[i];
        let end = (o.offset + chunk).min(o.data.len());
        let part = &o.data[o.offset..end];
        let last = part.is_empty();
        let sent = conn
            .change_property8(PropMode::REPLACE, o.requestor, o.property, o.kind, part)
            .is_ok();
        o.offset = end;
        o.last = Instant::now();
        let _ = conn.flush();
        if last || !sent {
            self.finish_outgoing(conn, i);
        }
        true
    }

    fn finish_outgoing(&mut self, conn: &RustConnection, i: usize) {
        let o = self.outgoing.swap_remove(i);
        if !self.outgoing.iter().any(|x| x.requestor == o.requestor) {
            let _ = conn.change_window_attributes(
                o.requestor,
                &ChangeWindowAttributesAux::new().event_mask(o.old_mask),
            );
        }
        let _ = conn.flush();
    }
}

enum TakePropOutcome {
    Ok(Atom, Vec<u8>),
    TooLarge,
    Err,
}

/// Exact 32-bit word limit (`cap/4 + 1`) for one bounded `GetProperty` read.
pub fn cap_words_for_bytes(cap: usize) -> u32 {
    u32::try_from((cap / 4).saturating_add(1)).unwrap_or(u32::MAX)
}

/// The desktop's own apps read a selection as one property and do not speak `INCR`. They are
/// recognised by the name of their receiving property; a property of any size is fine for them.
fn reads_whole_properties(conn: &RustConnection, property: Atom) -> bool {
    conn.get_atom_name(property)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|r| is_whole_property_reader(&r.name))
}

fn is_whole_property_reader(name: &[u8]) -> bool {
    name.starts_with(b"NFUA_") && !name.starts_with(b"NFUA_CLIPBOARD_INBOX_")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get<'a>(offers: &'a [Offer], target: &str) -> Option<&'a [u8]> {
        offers
            .iter()
            .find(|(t, _, _)| t == target)
            .map(|(_, _, d)| d.as_slice())
    }

    #[test]
    fn test_offers_text_html_and_raw_bytes() {
        let html = b"\xff\xfe<\0b\0>\0".to_vec(); // UTF-16 HTML must stay as it is
        let o = build_offers(
            vec![(M_TEXT.into(), b"hi".to_vec()), (M_HTML.into(), html.clone())],
            false,
            false,
        );
        for (t, _) in TEXT_TARGETS {
            assert_eq!(get(&o, t), Some(&b"hi"[..]), "{t}");
        }
        assert_eq!(get(&o, M_HTML), Some(&html[..]));
        // A TEXT request must be answered with a concrete encoding.
        assert!(o.iter().any(|(t, k, _)| t == "TEXT" && k == "UTF8_STRING"));

        let only_html = build_offers(vec![(M_HTML.into(), b"<b>x</b>".to_vec())], false, false);
        assert_eq!(get(&only_html, "UTF8_STRING"), Some(&b"x"[..]));
        let picture = build_offers(
            vec![("image/png".into(), vec![1]), (M_HTML.into(), b"<img>".to_vec())],
            false,
            false,
        );
        assert_eq!(get(&picture, "UTF8_STRING"), None);
    }

    #[test]
    fn test_offers_files_keep_source_bytes_and_add_companions() {
        let uris = b"file:///a%20b\r\nfile:///c\r\n".to_vec();
        let o = build_offers(vec![(M_URIS.into(), uris.clone())], true, true);
        assert_eq!(get(&o, M_URIS), Some(&uris[..]));
        assert_eq!(get(&o, M_GNOME), Some(&b"cut\nfile:///a%20b\nfile:///c"[..]));
        assert_eq!(get(&o, M_KDE_CUT), Some(&b"1"[..]));
        assert_eq!(get(&o, "UTF8_STRING"), Some(&b"/a b\n/c"[..]));

        let own = b"copy\nfile:///a%20b\nfile:///c\n".to_vec();
        let o = build_offers(
            vec![(M_URIS.into(), uris), (M_GNOME.into(), own.clone())],
            true,
            false,
        );
        assert_eq!(get(&o, M_GNOME), Some(&own[..]));
        assert_eq!(get(&o, M_KDE_CUT), Some(&b"0"[..]));
        assert_eq!(o.iter().filter(|(t, _, _)| t == M_GNOME).count(), 1);
    }

    #[test]
    fn test_text_decoding_and_gnome_uris() {
        assert_eq!(decode_text("Київ".as_bytes()), "Київ");
        assert_eq!(decode_text(b"caf\xe9"), "café");
        assert_eq!(
            uris_from_gnome(b"cut\nfile:///a\nfile:///b").as_deref(),
            Some(&b"file:///a\r\nfile:///b\r\n"[..])
        );
        assert_eq!(uris_from_gnome(b"file:///a"), None);
        assert_eq!(uris_from_gnome(b"copy\n"), None);
    }

    #[test]
    fn test_own_apps_get_whole_properties() {
        assert!(is_whole_property_reader(b"NFUA_CLIP_XFER"));
        assert!(is_whole_property_reader(b"NFUA_NOTEPAD_CLIP"));
        for other in ["GDK_SELECTION", "_QT_SELECTION", "XCLIP_OUT", "NFUA_CLIPBOARD_INBOX_3"] {
            assert!(!is_whole_property_reader(other.as_bytes()), "{other}");
        }
        assert_eq!(cap_words_for_bytes(0), 1);
        assert_eq!(cap_words_for_bytes(4), 2);
        assert_eq!(cap_words_for_bytes(1024), 257);
    }

    #[test]
    fn test_push_deferred_caps_queue_at_4096() {
        let mut q = VecDeque::new();
        for n in 0..5000u32 {
            let ev = Event::SelectionClear(SelectionClearEvent {
                response_type: x11rb::protocol::xproto::SELECTION_CLEAR_EVENT,
                sequence: 0,
                time: n,
                owner: 1,
                selection: 2,
            });
            if q.len() < MAX_DEFERRED_EVENTS {
                q.push_back(ev);
            }
        }
        assert_eq!(q.len(), MAX_DEFERRED_EVENTS);
    }
}
