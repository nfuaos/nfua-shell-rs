//! Full X11 XDND v5 drag-and-drop target helper (`text/uri-list` -> local `PathBuf`s).
//!
//! Usage:
//! 1. Create `let mut xdnd = XdndTarget::new(&conn)?;` and call `xdnd.advertise(&conn, win)?;`.
//! 2. Forward `Event::ClientMessage(ev)` to `xdnd.handle_client_message(&conn, win, &ev)`.
//! 3. Forward `Event::SelectionNotify(ev)` to `xdnd.handle_selection_notify(&conn, win, &ev)`
//!    to receive decoded local file paths (`Vec<PathBuf>`).

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConnectionExt, EventMask, MapState, PropMode,
    SelectionNotifyEvent, SelectionRequestEvent, Window,
};
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

/// XDND protocol version advertised via `XdndAware`.
pub const XDND_VERSION: u32 = 5;

/// High-level event produced by [`XdndTarget::handle_client_message`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XdndEvent {
    /// Event was not an XDND hover/leave/drop transition (or was `XdndEnter`).
    None,
    /// Pointer is hovering over the target window during a drag (root coordinates).
    Hover { root_x: i32, root_y: i32 },
    /// Drag left the target window without dropping.
    Leave,
    /// Source dropped onto the window; selection conversion has been requested.
    DropRequested,
}

/// Stateful X11 XDND v5 drop target accepting `text/uri-list` file drops.
#[derive(Debug, Clone)]
pub struct XdndTarget {
    pub xdnd_aware: Atom,
    pub xdnd_enter: Atom,
    pub xdnd_position: Atom,
    pub xdnd_status: Atom,
    pub xdnd_leave: Atom,
    pub xdnd_drop: Atom,
    pub xdnd_finished: Atom,
    pub xdnd_selection: Atom,
    pub xdnd_action_copy: Atom,
    pub xdnd_type_list: Atom,
    pub text_uri_list: Atom,
    pub xfer_prop: Atom,
    source: Option<Window>,
    accepts_uri_list: bool,
    version: u32,
}

impl XdndTarget {
    /// Intern all XDND v5 protocol atoms on `conn`.
    pub fn new<C: Connection>(conn: &C) -> Result<Self, String> {
        let intern = |name: &[u8]| -> Result<Atom, String> {
            conn.intern_atom(false, name)
                .map_err(|e| format!("intern {:?}: {e}", String::from_utf8_lossy(name)))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("intern reply {:?}: {e}", String::from_utf8_lossy(name)))
        };

        Ok(Self {
            xdnd_aware: intern(b"XdndAware")?,
            xdnd_enter: intern(b"XdndEnter")?,
            xdnd_position: intern(b"XdndPosition")?,
            xdnd_status: intern(b"XdndStatus")?,
            xdnd_leave: intern(b"XdndLeave")?,
            xdnd_drop: intern(b"XdndDrop")?,
            xdnd_finished: intern(b"XdndFinished")?,
            xdnd_selection: intern(b"XdndSelection")?,
            xdnd_action_copy: intern(b"XdndActionCopy")?,
            xdnd_type_list: intern(b"XdndTypeList")?,
            text_uri_list: intern(b"text/uri-list")?,
            xfer_prop: intern(b"NFUA_XDND_URI_LIST")?,
            source: None,
            accepts_uri_list: false,
            version: XDND_VERSION,
        })
    }

    /// Advertise XDND v5 support on `win` (`XdndAware` = `[5]`, type `XA_ATOM`).
    pub fn advertise<C: Connection>(&self, conn: &C, win: Window) -> Result<(), String> {
        conn.change_property32(
            PropMode::REPLACE,
            win,
            self.xdnd_aware,
            AtomEnum::ATOM,
            &[XDND_VERSION],
        )
        .map_err(|e| format!("advertise XdndAware: {e}"))?;
        let _ = conn.flush();
        Ok(())
    }

    /// Handle an incoming X11 `ClientMessageEvent`.
    ///
    /// Automatically replies `XdndStatus` (`XdndActionCopy`) on `XdndPosition` and calls
    /// `convert_selection(XdndSelection, text/uri-list)` on `XdndDrop`.
    pub fn handle_client_message<C: Connection>(
        &mut self,
        conn: &C,
        win: Window,
        ev: &ClientMessageEvent,
    ) -> XdndEvent {
        let d = ev.data.as_data32();

        if ev.type_ == self.xdnd_enter {
            let source = d[0];
            let flags = d[1];
            let version = (flags >> 24) & 0xff;
            let has_type_list = (flags & 1) != 0;

            let mut offers_uri = d[2] == self.text_uri_list
                || d[3] == self.text_uri_list
                || d[4] == self.text_uri_list;

            if !offers_uri && has_type_list && source != 0 {
                if let Ok(Ok(rep)) = conn
                    .get_property(false, source, self.xdnd_type_list, AtomEnum::ATOM, 0, 256)
                    .map(|c| c.reply())
                {
                    if let Some(mut it) = rep.value32() {
                        offers_uri = it.any(|a| a == self.text_uri_list);
                    }
                }
            }

            self.source = if source != 0 { Some(source) } else { None };
            self.version = version.min(XDND_VERSION);
            self.accepts_uri_list = offers_uri;
            return XdndEvent::None;
        }

        if ev.type_ == self.xdnd_position {
            let source = d[0];
            if source != 0 && self.source != Some(source) {
                self.source = Some(source);
                self.accepts_uri_list = true;
            }
            let packed = d[2];
            let root_x = ((packed >> 16) & 0xffff) as u16 as i16 as i32;
            let root_y = (packed & 0xffff) as u16 as i16 as i32;

            if source != 0 {
                let flags: u32 = if self.accepts_uri_list { 1 } else { 0 };
                let action: u32 = if self.accepts_uri_list {
                    self.xdnd_action_copy
                } else {
                    0
                };
                let status = ClientMessageEvent::new(
                    32,
                    source,
                    self.xdnd_status,
                    [win, flags, 0, 0, action],
                );
                let _ = conn.send_event(false, source, EventMask::NO_EVENT, status);
                let _ = conn.flush();
            }
            return XdndEvent::Hover { root_x, root_y };
        }

        if ev.type_ == self.xdnd_leave {
            self.reset();
            return XdndEvent::Leave;
        }

        if ev.type_ == self.xdnd_drop {
            let source = d[0];
            let time = if d[2] != 0 {
                d[2]
            } else {
                x11rb::CURRENT_TIME
            };
            if source != 0 {
                self.source = Some(source);
            }
            if self.accepts_uri_list {
                let _ = conn.delete_property(win, self.xfer_prop);
                let _ = conn.convert_selection(
                    win,
                    self.xdnd_selection,
                    self.text_uri_list,
                    self.xfer_prop,
                    time,
                );
                let _ = conn.flush();
            } else if let Some(src) = self.source {
                self.send_finished(conn, win, src, false);
                self.reset();
            }
            return XdndEvent::DropRequested;
        }

        XdndEvent::None
    }

    /// Handle an incoming `SelectionNotifyEvent` for `XdndSelection`.
    ///
    /// Reads the dropped `text/uri-list` property, decodes `file://` URIs (with full UTF-8
    /// `%XX` percent-decoding), sends `XdndFinished` back to the drag source, and returns
    /// the decoded local paths.
    pub fn handle_selection_notify<C: Connection>(
        &mut self,
        conn: &C,
        win: Window,
        ev: &SelectionNotifyEvent,
    ) -> Option<Vec<PathBuf>> {
        if ev.selection != self.xdnd_selection {
            return None;
        }

        let src = self.source;
        let mut paths = None;

        if ev.property != x11rb::NONE {
            if let Ok(Ok(rep)) = conn
                .get_property(true, win, ev.property, AtomEnum::ANY, 0, 1024 * 1024)
                .map(|c| c.reply())
            {
                let raw = String::from_utf8_lossy(&rep.value);
                let parsed = parse_uri_list(&raw);
                paths = Some(parsed);
            }
        }

        let accepted = paths.as_ref().is_some_and(|v| !v.is_empty());
        if let Some(source) = src {
            self.send_finished(conn, win, source, accepted);
        }
        self.reset();
        paths
    }

    fn send_finished<C: Connection>(&self, conn: &C, win: Window, source: Window, accepted: bool) {
        let flags: u32 = if accepted { 1 } else { 0 };
        let action: u32 = if accepted { self.xdnd_action_copy } else { 0 };
        let msg = ClientMessageEvent::new(32, source, self.xdnd_finished, [win, flags, action, 0, 0]);
        let _ = conn.send_event(false, source, EventMask::NO_EVENT, msg);
        let _ = conn.flush();
    }

    fn reset(&mut self) {
        self.source = None;
        self.accepts_uri_list = false;
    }
}

/// Encode local filesystem [`PathBuf`]s into an RFC 2483 `text/uri-list` payload.
pub fn format_uri_list(paths: &[PathBuf]) -> String {
    let mut out = String::new();
    for p in paths {
        out.push_str("file://");
        for &b in p.as_os_str().as_bytes() {
            let safe = b.is_ascii_alphanumeric()
                || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
            if safe {
                out.push(b as char);
            } else {
                use std::fmt::Write;
                let _ = write!(&mut out, "%{b:02X}");
            }
        }
        out.push_str("\r\n");
    }
    out
}

/// Stateful X11 XDND v5 drag source for dragging files (`text/uri-list`) out of
/// Desktop / File Explorer onto the Taskbar (hover-to-raise) and into external apps.
#[derive(Debug, Clone)]
pub struct XdndSource {
    pub xdnd_aware: Atom,
    pub xdnd_proxy: Atom,
    pub xdnd_enter: Atom,
    pub xdnd_position: Atom,
    pub xdnd_status: Atom,
    pub xdnd_leave: Atom,
    pub xdnd_drop: Atom,
    pub xdnd_finished: Atom,
    pub xdnd_selection: Atom,
    pub xdnd_action_copy: Atom,
    pub xdnd_action_move: Atom,
    pub xdnd_type_list: Atom,
    pub text_uri_list: Atom,
    pub text_plain_utf8: Atom,
    pub text_plain: Atom,
    pub utf8_string: Atom,
    pub targets_atom: Atom,
    active: bool,
    uri_payload: Vec<u8>,
    plain_payload: Vec<u8>,
    ignore_wins: Vec<Window>,
    current_target: Option<Window>,
    current_proxy: Option<Window>,
    current_version: u32,
    target_accepts: bool,
    waiting_finish: bool,
}

impl XdndSource {
    /// Intern all XDND v5 drag-source atoms on `conn`.
    pub fn new<C: Connection>(conn: &C) -> Result<Self, String> {
        let intern = |name: &[u8]| -> Result<Atom, String> {
            conn.intern_atom(false, name)
                .map_err(|e| format!("intern {:?}: {e}", String::from_utf8_lossy(name)))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("intern reply {:?}: {e}", String::from_utf8_lossy(name)))
        };

        Ok(Self {
            xdnd_aware: intern(b"XdndAware")?,
            xdnd_proxy: intern(b"XdndProxy")?,
            xdnd_enter: intern(b"XdndEnter")?,
            xdnd_position: intern(b"XdndPosition")?,
            xdnd_status: intern(b"XdndStatus")?,
            xdnd_leave: intern(b"XdndLeave")?,
            xdnd_drop: intern(b"XdndDrop")?,
            xdnd_finished: intern(b"XdndFinished")?,
            xdnd_selection: intern(b"XdndSelection")?,
            xdnd_action_copy: intern(b"XdndActionCopy")?,
            xdnd_action_move: intern(b"XdndActionMove")?,
            xdnd_type_list: intern(b"XdndTypeList")?,
            text_uri_list: intern(b"text/uri-list")?,
            text_plain_utf8: intern(b"text/plain;charset=utf-8")?,
            text_plain: intern(b"text/plain")?,
            utf8_string: intern(b"UTF8_STRING")?,
            targets_atom: intern(b"TARGETS")?,
            active: false,
            uri_payload: Vec::new(),
            plain_payload: Vec::new(),
            ignore_wins: Vec::new(),
            current_target: None,
            current_proxy: None,
            current_version: XDND_VERSION,
            target_accepts: false,
            waiting_finish: false,
        })
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn current_target(&self) -> Option<Window> {
        self.current_target
    }

    pub fn target_accepts(&self) -> bool {
        self.target_accepts
    }

    /// Start an XDND drag offering `paths` from `source_win`.
    /// Windows in `ignore_wins` (e.g. our own desktop/ghost windows) are skipped during hit-testing.
    pub fn begin<C: Connection>(
        &mut self,
        conn: &C,
        source_win: Window,
        paths: &[PathBuf],
        ignore_wins: Vec<Window>,
        timestamp: u32,
    ) {
        self.uri_payload = format_uri_list(paths).into_bytes();
        self.plain_payload = paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("\n")
            .into_bytes();
        self.ignore_wins = ignore_wins;
        if !self.ignore_wins.contains(&source_win) {
            self.ignore_wins.push(source_win);
        }
        self.current_target = None;
        self.current_proxy = None;
        self.current_version = XDND_VERSION;
        self.target_accepts = false;
        self.waiting_finish = false;
        self.active = !paths.is_empty();

        if self.active {
            let types = [
                self.text_uri_list,
                self.text_plain_utf8,
                self.utf8_string,
                self.text_plain,
            ];
            let _ = conn.change_property32(
                PropMode::REPLACE,
                source_win,
                self.xdnd_type_list,
                AtomEnum::ATOM,
                &types,
            );
            let _ = conn.set_selection_owner(source_win, self.xdnd_selection, timestamp);
            let _ = conn.flush();
        }
    }

    /// Add an auxiliary window (such as a floating drag-ghost popup) to the hit-test ignore list.
    pub fn add_ignore_window(&mut self, win: Window) {
        if win != 0 && !self.ignore_wins.contains(&win) {
            self.ignore_wins.push(win);
        }
    }

    /// Update pointer root coordinates during an active drag.
    /// Sends `XdndLeave` / `XdndEnter` / `XdndPosition` as the pointer moves across external
    /// `XdndAware` windows (including the NFUA Taskbar for hover-to-raise!).
    pub fn update_motion<C: Connection>(
        &mut self,
        conn: &C,
        root: Window,
        source_win: Window,
        root_x: i32,
        root_y: i32,
        timestamp: u32,
    ) -> Option<Window> {
        if !self.active {
            return None;
        }
        let found = self.find_xdnd_target_at(conn, root, root_x, root_y);
        let new_target = found.map(|(w, _, _)| w);

        if new_target != self.current_target {
            if let (Some(old_t), Some(old_p)) = (self.current_target, self.current_proxy) {
                self.send_leave(conn, source_win, old_p, old_t);
            }
            self.current_target = None;
            self.current_proxy = None;
            self.target_accepts = false;

            if let Some((target, proxy, ver)) = found {
                self.current_target = Some(target);
                self.current_proxy = Some(proxy);
                self.current_version = ver.min(XDND_VERSION);
                self.send_enter(conn, source_win, proxy, target, self.current_version);
            }
        }

        if let (Some(target), Some(proxy)) = (self.current_target, self.current_proxy) {
            let packed = (((root_x as i16) as u16 as u32) << 16) | ((root_y as i16) as u16 as u32);
            let msg = ClientMessageEvent::new(
                32,
                target,
                self.xdnd_position,
                [source_win, 0, packed, timestamp, self.xdnd_action_copy],
            );
            let _ = conn.send_event(false, proxy, EventMask::NO_EVENT, msg);
            let _ = conn.flush();
        }

        self.current_target
    }

    /// Handle incoming `XdndStatus` / `XdndFinished` client messages from the target window.
    pub fn handle_client_message(&mut self, ev: &ClientMessageEvent) -> bool {
        let d = ev.data.as_data32();
        if ev.type_ == self.xdnd_status {
            if self.current_target == Some(d[0]) || self.current_proxy == Some(d[0]) {
                self.target_accepts = (d[1] & 1) != 0;
            }
            return true;
        }
        if ev.type_ == self.xdnd_finished {
            if self.waiting_finish {
                self.waiting_finish = false;
                self.active = false;
                self.current_target = None;
                self.current_proxy = None;
            }
            return true;
        }
        false
    }

    /// Serve incoming `SelectionRequest` events for `XdndSelection`.
    pub fn handle_selection_request<C: Connection>(
        &self,
        conn: &C,
        req: &SelectionRequestEvent,
    ) -> bool {
        if req.selection != self.xdnd_selection {
            return false;
        }
        let prop = if req.property != x11rb::NONE {
            req.property
        } else {
            req.target
        };
        let mut ok = false;

        if req.target == self.targets_atom {
            let targets = [
                self.targets_atom,
                self.text_uri_list,
                self.text_plain_utf8,
                self.utf8_string,
                self.text_plain,
                u32::from(AtomEnum::STRING),
            ];
            ok = conn
                .change_property32(PropMode::REPLACE, req.requestor, prop, AtomEnum::ATOM, &targets)
                .is_ok();
        } else if req.target == self.text_uri_list {
            ok = conn
                .change_property8(
                    PropMode::REPLACE,
                    req.requestor,
                    prop,
                    self.text_uri_list,
                    &self.uri_payload,
                )
                .is_ok();
        } else if req.target == self.text_plain_utf8
            || req.target == self.utf8_string
            || req.target == self.text_plain
            || req.target == u32::from(AtomEnum::STRING)
        {
            ok = conn
                .change_property8(
                    PropMode::REPLACE,
                    req.requestor,
                    prop,
                    req.target,
                    &self.plain_payload,
                )
                .is_ok();
        }

        let notify = SelectionNotifyEvent {
            response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: req.time,
            requestor: req.requestor,
            selection: req.selection,
            target: req.target,
            property: if ok { prop } else { x11rb::NONE },
        };
        let _ = conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify);
        let _ = conn.flush();
        true
    }

    /// Complete the drag on button release: sends `XdndDrop` if hovering an external target
    /// (returning `true` when an external drop was dispatched so the caller does not also
    /// perform a local desktop move), or `XdndLeave` if not accepted.
    pub fn finish_drop<C: Connection>(
        &mut self,
        conn: &C,
        source_win: Window,
        timestamp: u32,
    ) -> bool {
        if !self.active {
            return false;
        }
        let dispatched = if let (Some(target), Some(proxy)) = (self.current_target, self.current_proxy) {
            if self.target_accepts {
                let msg = ClientMessageEvent::new(
                    32,
                    target,
                    self.xdnd_drop,
                    [source_win, 0, timestamp, 0, 0],
                );
                let _ = conn.send_event(false, proxy, EventMask::NO_EVENT, msg);
                let _ = conn.flush();
                self.waiting_finish = true;
                true
            } else {
                self.send_leave(conn, source_win, proxy, target);
                false
            }
        } else {
            false
        };

        self.active = false;
        if !dispatched {
            self.current_target = None;
            self.current_proxy = None;
            self.target_accepts = false;
        }
        dispatched
    }

    /// Cancel an in-progress drag (e.g. Escape key) and notify any hovered target via `XdndLeave`.
    pub fn cancel<C: Connection>(&mut self, conn: &C, source_win: Window) {
        if let (Some(target), Some(proxy)) = (self.current_target, self.current_proxy) {
            self.send_leave(conn, source_win, proxy, target);
        }
        self.active = false;
        self.waiting_finish = false;
        self.current_target = None;
        self.current_proxy = None;
        self.target_accepts = false;
    }

    fn send_enter<C: Connection>(
        &self,
        conn: &C,
        source_win: Window,
        proxy: Window,
        target: Window,
        ver: u32,
    ) {
        // Bit 0 = 1 -> XdndTypeList property has >3 types, plus inline top 3 types.
        let flags = (ver << 24) | 1;
        let msg = ClientMessageEvent::new(
            32,
            target,
            self.xdnd_enter,
            [
                source_win,
                flags,
                self.text_uri_list,
                self.text_plain_utf8,
                self.utf8_string,
            ],
        );
        let _ = conn.send_event(false, proxy, EventMask::NO_EVENT, msg);
        let _ = conn.flush();
    }

    fn send_leave<C: Connection>(
        &self,
        conn: &C,
        source_win: Window,
        proxy: Window,
        target: Window,
    ) {
        let msg = ClientMessageEvent::new(32, target, self.xdnd_leave, [source_win, 0, 0, 0, 0]);
        let _ = conn.send_event(false, proxy, EventMask::NO_EVENT, msg);
        let _ = conn.flush();
    }

    fn check_xdnd_aware<C: Connection>(&self, conn: &C, win: Window) -> Option<(Window, u32)> {
        // Check XdndProxy first (per XDND v5 spec: proxy must also point to itself)
        let mut proxy = win;
        if let Ok(Ok(rep)) = conn
            .get_property(false, win, self.xdnd_proxy, AtomEnum::WINDOW, 0, 1)
            .map(|c| c.reply())
        {
            if let Some(p) = rep.value32().and_then(|mut it| it.next()) {
                if p != 0 {
                    if let Ok(Ok(rep2)) = conn
                        .get_property(false, p, self.xdnd_proxy, AtomEnum::WINDOW, 0, 1)
                        .map(|c| c.reply())
                    {
                        if rep2.value32().and_then(|mut it| it.next()) == Some(p) {
                            proxy = p;
                        }
                    }
                }
            }
        }
        let rep = conn
            .get_property(false, proxy, self.xdnd_aware, AtomEnum::ANY, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        let ver = rep.value32()?.next()?;
        if ver >= 3 {
            Some((proxy, ver))
        } else {
            None
        }
    }

    /// Recursively find the topmost mapped window at `(root_x, root_y)` that advertises `XdndAware`.
    fn find_xdnd_target_at<C: Connection>(
        &self,
        conn: &C,
        parent: Window,
        rx: i32,
        ry: i32,
    ) -> Option<(Window, Window, u32)> {
        self.find_xdnd_target_rec(conn, parent, 0, 0, rx, ry, 0)
    }

    #[allow(clippy::too_many_arguments)]
    fn find_xdnd_target_rec<C: Connection>(
        &self,
        conn: &C,
        parent: Window,
        parent_rx: i32,
        parent_ry: i32,
        rx: i32,
        ry: i32,
        depth: u8,
    ) -> Option<(Window, Window, u32)> {
        if depth > 6 {
            return None;
        }
        let tree = conn.query_tree(parent).ok()?.reply().ok()?;
        // Children are ordered bottom-to-top -> iterate in reverse (topmost first).
        for &child in tree.children.iter().rev() {
            if self.ignore_wins.contains(&child) {
                continue;
            }
            let Ok(Ok(attrs)) = conn.get_window_attributes(child).map(|c| c.reply()) else {
                continue;
            };
            if attrs.map_state != MapState::VIEWABLE {
                continue;
            }
            let Ok(Ok(geom)) = conn.get_geometry(child).map(|c| c.reply()) else {
                continue;
            };
            let cx = parent_rx + i32::from(geom.x);
            let cy = parent_ry + i32::from(geom.y);
            let cw = i32::from(geom.width);
            let ch = i32::from(geom.height);
            if rx < cx || rx >= cx + cw || ry < cy || ry >= cy + ch {
                continue;
            }
            // Check this window first (top-level client or dock like Taskbar),
            // otherwise descend into WM frame wrapper (e.g. xfwm4 frame -> app client)!
            if let Some((proxy, ver)) = self.check_xdnd_aware(conn, child) {
                return Some((child, proxy, ver));
            }
            if let Some(hit) = self.find_xdnd_target_rec(conn, child, cx, cy, rx, ry, depth + 1) {
                return Some(hit);
            }
            // Topmost opaque non-XdndAware window occludes windows beneath it.
            return None;
        }
        None
    }
}

/// Parse an RFC 2483 `text/uri-list` payload into local filesystem [`PathBuf`]s.
///
/// - Ignores blank lines and `#` comments.
/// - Accepts `file:///path` and `file://localhost/path` URIs.
/// - Decodes `%XX` percent-encoded byte sequences (including multi-byte UTF-8 names).
pub fn parse_uri_list(raw: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(rest) = trimmed.strip_prefix("file://") else {
            continue;
        };
        let path_part = if let Some(after_local) = rest.strip_prefix("localhost/") {
            format!("/{after_local}")
        } else if rest.starts_with('/') {
            rest.to_string()
        } else {
            // Remote host URI (e.g. file://other-host/share) — skip
            continue;
        };

        let decoded = percent_decode_bytes(&path_part);
        if !decoded.is_empty() {
            out.push(PathBuf::from(OsString::from_vec(decoded)));
        }
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_bytes(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_uri_list_utf8_percent_decoding_and_comments() {
        let raw = concat!(
            "# comment line\r\n",
            "file:///tmp/my%20file%20%251.txt\r\n",
            "file://localhost/home/user/%D0%9F%D1%80%D0%B8%D0%B2%D1%96%D1%82%20%D1%81%D0%B2%D1%96%D1%82.png\n",
            "https://example.com/ignored.html\r\n",
            "file://remote-host/share/skip.txt\r\n",
            "\r\n",
            "file:///var/data/literal%ZZbad.bin\n"
        );
        let paths = parse_uri_list(raw);
        assert_eq!(paths.len(), 3);
        assert_eq!(paths[0], PathBuf::from("/tmp/my file %1.txt"));
        assert_eq!(paths[1], PathBuf::from("/home/user/Привіт світ.png"));
        assert_eq!(paths[2], PathBuf::from("/var/data/literal%ZZbad.bin"));
    }
}
