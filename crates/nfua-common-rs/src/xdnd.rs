//! Full X11 XDND v5 drag-and-drop target & source engine (`text/uri-list` +
//! `x-special/gnome-copied-files` <-> local `PathBuf`s).
//!
//! Target usage:
//! 1. Create `let mut xdnd = XdndTarget::new(&conn)?;` and call `xdnd.advertise(&conn, win)?;`.
//! 2. Forward `Event::ClientMessage(ev)` to `xdnd.handle_client_message(&conn, win, &ev)`.
//! 3. Forward `Event::SelectionNotify(ev)` to `xdnd.handle_selection_notify(&conn, win, &ev)`
//!    to receive decoded local file paths (`Vec<PathBuf>`).
//! 4. Forward `Event::PropertyNotify(ev)` to `xdnd.handle_property_notify(&conn, win, &ev)`
//!    for incremental (`INCR`) large drops (> 256 KB).
//!
//! Source usage:
//! 1. Create `let mut src = XdndSource::new(&conn)?;` and call `src.begin(...)`.
//! 2. Forward pointer motion to `src.update_motion(...)` or `src.update_motion_with_action(...)`.
//! 3. Forward `Event::ClientMessage(ev)` to `src.handle_client_message_with_conn(&conn, win, &ev)`.
//! 4. Forward `Event::SelectionRequest(req)` to `src.handle_selection_request(&conn, &req)`.
//! 5. On release call `src.finish_drop(&conn, win, ts)` and periodically call
//!    `src.poll_pending_drop(&conn)` while `src.has_pending_drop()` is true.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::shape::{ConnectionExt as ShapeConnectionExt, SK};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConnectionExt, EventMask, MapState, PropMode, Property,
    PropertyNotifyEvent, Rectangle, SelectionNotifyEvent, SelectionRequestEvent, Window,
    WindowClass,
};
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

/// XDND protocol version advertised via `XdndAware`.
pub const XDND_VERSION: u32 = 5;

/// Timeout before an unacknowledged `XdndPosition` or deferred `pending_drop` expires.
const XDND_STATUS_TIMEOUT: Duration = Duration::from_millis(250);

/// Maximum buffered size for an incremental (`INCR`) drop transfer (16 MiB).
const MAX_INCR_BYTES: usize = 16 * 1024 * 1024;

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

/// Stateful X11 XDND v5 drop target accepting `text/uri-list` and
/// `x-special/gnome-copied-files` file drops (including `INCR` large transfers).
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
    pub xdnd_action_move: Atom,
    pub xdnd_type_list: Atom,
    pub text_uri_list: Atom,
    pub gnome_copied_files: Atom,
    pub incr_atom: Atom,
    pub xfer_prop: Atom,
    source: Option<Window>,
    accepts_uri_list: bool,
    accepted_type: Option<Atom>,
    negotiated_action: Atom,
    version: u32,
    incr_active: bool,
    incr_prop: Atom,
    incr_target: Atom,
    incr_source: Option<Window>,
    incr_buf: Vec<u8>,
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

        let xdnd_action_copy = intern(b"XdndActionCopy")?;
        Ok(Self {
            xdnd_aware: intern(b"XdndAware")?,
            xdnd_enter: intern(b"XdndEnter")?,
            xdnd_position: intern(b"XdndPosition")?,
            xdnd_status: intern(b"XdndStatus")?,
            xdnd_leave: intern(b"XdndLeave")?,
            xdnd_drop: intern(b"XdndDrop")?,
            xdnd_finished: intern(b"XdndFinished")?,
            xdnd_selection: intern(b"XdndSelection")?,
            xdnd_action_copy,
            xdnd_action_move: intern(b"XdndActionMove")?,
            xdnd_type_list: intern(b"XdndTypeList")?,
            text_uri_list: intern(b"text/uri-list")?,
            gnome_copied_files: intern(b"x-special/gnome-copied-files")?,
            incr_atom: intern(b"INCR")?,
            xfer_prop: intern(b"NFUA_XDND_URI_LIST")?,
            source: None,
            accepts_uri_list: false,
            accepted_type: None,
            negotiated_action: xdnd_action_copy,
            version: XDND_VERSION,
            incr_active: false,
            incr_prop: x11rb::NONE,
            incr_target: x11rb::NONE,
            incr_source: None,
            incr_buf: Vec::new(),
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

    /// Negotiated action from the most recent `XdndPosition` (`XdndActionMove` or `XdndActionCopy`).
    pub fn negotiated_action(&self) -> Atom {
        self.negotiated_action
    }

    /// Returns `true` when an incremental (`INCR`) selection transfer is currently in progress.
    pub fn is_incr_active(&self) -> bool {
        self.incr_active
    }

    /// Handle an incoming X11 `ClientMessageEvent`.
    ///
    /// Automatically replies `XdndStatus` (with bit 1 set so sources continuously deliver
    /// `XdndPosition`, and negotiating `XdndActionMove` vs `XdndActionCopy`) and calls
    /// `convert_selection` on `XdndDrop`.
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

            let inline = [d[2], d[3], d[4]];
            let mut offers_uri = inline.contains(&self.text_uri_list);
            let mut offers_gnome = inline.contains(&self.gnome_copied_files);

            if !offers_uri && has_type_list && source != 0 {
                if let Ok(Ok(rep)) = conn
                    .get_property(false, source, self.xdnd_type_list, AtomEnum::ANY, 0, 1024)
                    .map(|c| c.reply())
                {
                    if let Some(it) = rep.value32() {
                        for a in it {
                            if a == self.text_uri_list {
                                offers_uri = true;
                                break;
                            }
                            if a == self.gnome_copied_files {
                                offers_gnome = true;
                            }
                        }
                    }
                }
            }

            let chosen = if offers_uri {
                Some(self.text_uri_list)
            } else if offers_gnome {
                Some(self.gnome_copied_files)
            } else {
                None
            };

            self.reset_incr();
            self.source = if source != 0 { Some(source) } else { None };
            self.version = version.min(XDND_VERSION);
            self.accepted_type = chosen;
            self.accepts_uri_list = chosen.is_some();
            self.negotiated_action = self.xdnd_action_copy;
            return XdndEvent::None;
        }

        if ev.type_ == self.xdnd_position {
            let source = d[0];
            if source != 0 && self.source != Some(source) {
                self.source = Some(source);
                self.accepts_uri_list = true;
                self.accepted_type = Some(self.text_uri_list);
            }
            let packed = d[2];
            let root_x = ((packed >> 16) & 0xffff) as u16 as i16 as i32;
            let root_y = (packed & 0xffff) as u16 as i16 as i32;

            let req_action = d[4];
            let action: u32 = if self.accepts_uri_list {
                let chosen = if req_action == self.xdnd_action_move {
                    self.xdnd_action_move
                } else {
                    self.xdnd_action_copy
                };
                self.negotiated_action = chosen;
                chosen
            } else {
                self.negotiated_action = 0;
                0
            };

            if source != 0 {
                // Bit 1 (0x2) asks the drag source to keep sending XdndPosition updates.
                let flags: u32 = if self.accepts_uri_list { 0x3 } else { 0x2 };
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
                let target_type = self.accepted_type.unwrap_or(self.text_uri_list);
                let _ = conn.delete_property(win, self.xfer_prop);
                let _ = conn.convert_selection(
                    win,
                    self.xdnd_selection,
                    target_type,
                    self.xfer_prop,
                    time,
                );
                let _ = conn.flush();
            } else if let Some(src) = self.source {
                self.send_finished(conn, win, src, false, 0);
                self.reset();
            }
            return XdndEvent::DropRequested;
        }

        XdndEvent::None
    }

    /// Handle an incoming `SelectionNotifyEvent` for `XdndSelection`.
    ///
    /// Reads the dropped `text/uri-list` or `x-special/gnome-copied-files` property, decodes
    /// `file://` URIs (with full UTF-8 `%XX` percent-decoding), sends `XdndFinished` back to
    /// the drag source, and returns the decoded local paths.
    ///
    /// If the source responds with an `INCR` property, incremental assembly is armed and
    /// `None` is returned until [`Self::handle_property_notify`] receives the terminating
    /// zero-length chunk.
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
                if rep.type_ == self.incr_atom {
                    // Property was deleted by `get_property(true, ...)`, signaling the source
                    // to write the first INCR chunk. Wait for PropertyNotify(NEW_VALUE) chunks.
                    self.incr_active = true;
                    self.incr_prop = ev.property;
                    self.incr_target = if ev.target != x11rb::NONE {
                        ev.target
                    } else {
                        self.accepted_type.unwrap_or(self.text_uri_list)
                    };
                    self.incr_source = src;
                    self.incr_buf.clear();
                    let _ = conn.flush();
                    return None;
                }
                let raw = String::from_utf8_lossy(&rep.value);
                let is_gnome = ev.target == self.gnome_copied_files
                    || rep.type_ == self.gnome_copied_files
                    || self.accepted_type == Some(self.gnome_copied_files);
                let parsed = if is_gnome {
                    parse_gnome_copied_files(&raw)
                } else {
                    parse_uri_list(&raw)
                };
                paths = Some(parsed);
            }
        }

        let accepted = paths.as_ref().is_some_and(|v| !v.is_empty());
        let action = if accepted { self.negotiated_action } else { 0 };
        if let Some(source) = src {
            self.send_finished(conn, win, source, accepted, action);
        }
        self.reset();
        paths
    }

    /// Handle incoming `PropertyNotifyEvent` chunks during an incremental (`INCR`) drop.
    ///
    /// Returns `Some(paths)` once the terminating zero-length chunk arrives and `XdndFinished`
    /// has been sent back to the drag source.
    pub fn handle_property_notify<C: Connection>(
        &mut self,
        conn: &C,
        win: Window,
        ev: &PropertyNotifyEvent,
    ) -> Option<Vec<PathBuf>> {
        if !self.incr_active
            || ev.window != win
            || ev.atom != self.incr_prop
            || ev.state != Property::NEW_VALUE
        {
            return None;
        }

        let rep = conn
            .get_property(true, win, self.incr_prop, AtomEnum::ANY, 0, 1024 * 1024)
            .ok()?
            .reply()
            .ok()?;

        if rep.value.is_empty() {
            let raw = String::from_utf8_lossy(&self.incr_buf);
            let parsed = if self.incr_target == self.gnome_copied_files {
                parse_gnome_copied_files(&raw)
            } else {
                parse_uri_list(&raw)
            };
            let accepted = !parsed.is_empty();
            let action = if accepted { self.negotiated_action } else { 0 };
            if let Some(source) = self.incr_source.or(self.source) {
                self.send_finished(conn, win, source, accepted, action);
            }
            self.reset();
            return Some(parsed);
        }

        if self.incr_buf.len().saturating_add(rep.value.len()) <= MAX_INCR_BYTES {
            self.incr_buf.extend_from_slice(&rep.value);
        }
        let _ = conn.flush();
        None
    }

    fn send_finished<C: Connection>(
        &self,
        conn: &C,
        win: Window,
        source: Window,
        accepted: bool,
        action: Atom,
    ) {
        let flags: u32 = if accepted { 1 } else { 0 };
        let act: u32 = if accepted {
            if action != 0 {
                action
            } else {
                self.xdnd_action_copy
            }
        } else {
            0
        };
        let msg = ClientMessageEvent::new(32, source, self.xdnd_finished, [win, flags, act, 0, 0]);
        let _ = conn.send_event(false, source, EventMask::NO_EVENT, msg);
        let _ = conn.flush();
    }

    fn reset_incr(&mut self) {
        self.incr_active = false;
        self.incr_prop = x11rb::NONE;
        self.incr_target = x11rb::NONE;
        self.incr_source = None;
        self.incr_buf.clear();
    }

    fn reset(&mut self) {
        self.source = None;
        self.accepts_uri_list = false;
        self.accepted_type = None;
        self.negotiated_action = self.xdnd_action_copy;
        self.reset_incr();
    }
}

/// Encode a single local filesystem [`Path`] as a percent-encoded `file://` URI.
fn format_file_uri(p: &Path, out: &mut String) {
    out.push_str("file://");
    for &b in p.as_os_str().as_bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
    }
}

/// Encode local filesystem [`PathBuf`]s into an RFC 2483 `text/uri-list` payload.
pub fn format_uri_list(paths: &[PathBuf]) -> String {
    let mut out = String::new();
    for p in paths {
        format_file_uri(p, &mut out);
        out.push_str("\r\n");
    }
    out
}

/// Encode local filesystem [`PathBuf`]s into an `x-special/gnome-copied-files` payload
/// (`"copy\n"` followed by `file://` URIs separated by `\n`, with no `\r`).
pub fn format_gnome_copied_files(paths: &[PathBuf]) -> String {
    if paths.is_empty() {
        return String::new();
    }
    let mut out = String::from("copy");
    for p in paths {
        out.push('\n');
        format_file_uri(p, &mut out);
    }
    out
}

/// Parse an `x-special/gnome-copied-files` payload into local filesystem [`PathBuf`]s,
/// stripping any leading `copy` / `cut` header line.
pub fn parse_gnome_copied_files(raw: &str) -> Vec<PathBuf> {
    let mut lines = raw.lines();
    let Some(first) = lines.next() else {
        return Vec::new();
    };
    let head = first.trim();
    if head.eq_ignore_ascii_case("copy") || head.eq_ignore_ascii_case("cut") {
        let rest = lines.collect::<Vec<_>>().join("\n");
        parse_uri_list(&rest)
    } else {
        parse_uri_list(raw)
    }
}

fn pack_coords(x: i32, y: i32) -> u32 {
    (((x as i16) as u16 as u32) << 16) | ((y as i16) as u16 as u32)
}

fn point_in_opt_rect(rect: Option<(i32, i32, i32, i32)>, x: i32, y: i32) -> bool {
    if let Some((rx, ry, rw, rh)) = rect {
        x >= rx && x < rx.saturating_add(rw) && y >= ry && y < ry.saturating_add(rh)
    } else {
        false
    }
}

fn rect_contains(r: Rectangle, x: i32, y: i32) -> bool {
    let rx = i32::from(r.x);
    let ry = i32::from(r.y);
    let rw = i32::from(r.width);
    let rh = i32::from(r.height);
    x >= rx && x < rx + rw && y >= ry && y < ry + rh
}

/// Check whether `(local_x, local_y)` (relative to `win`'s inner origin) lies inside
/// both `SK::INPUT` and `SK::BOUNDING` X11 SHAPE regions of `win`.
///
/// Click-through overlays (empty `SK::INPUT`) and shaped corner overlays (such as
/// `nfua-wm`'s `c.rounding.pieces`) return `false` so they never occlude real XDND targets.
fn point_in_window_shape<C: Connection>(conn: &C, win: Window, local_x: i32, local_y: i32) -> bool {
    if let Ok(Ok(rep)) = conn
        .shape_get_rectangles(win, SK::INPUT)
        .map(|c| c.reply())
    {
        if !rep
            .rectangles
            .iter()
            .any(|&r| rect_contains(r, local_x, local_y))
        {
            return false;
        }
    }

    if let Ok(Ok(ext)) = conn.shape_query_extents(win).map(|c| c.reply()) {
        if ext.bounding_shaped {
            let ex = i32::from(ext.bounding_shape_extents_x);
            let ey = i32::from(ext.bounding_shape_extents_y);
            let ew = i32::from(ext.bounding_shape_extents_width);
            let eh = i32::from(ext.bounding_shape_extents_height);
            if local_x < ex || local_x >= ex + ew || local_y < ey || local_y >= ey + eh {
                return false;
            }
            if let Ok(Ok(rep)) = conn
                .shape_get_rectangles(win, SK::BOUNDING)
                .map(|c| c.reply())
            {
                if !rep
                    .rectangles
                    .iter()
                    .any(|&r| rect_contains(r, local_x, local_y))
                {
                    return false;
                }
            }
        }
    }

    true
}

/// Stateful X11 XDND v5 drag source for dragging files (`text/uri-list` +
/// `x-special/gnome-copied-files`) out of Desktop / Explorer / PhotoViewer onto the Taskbar
/// (hover-to-raise) and into external apps (Chrome, Electron, GTK, Qt, etc.).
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
    pub xdnd_action_link: Atom,
    pub xdnd_action_list: Atom,
    pub xdnd_type_list: Atom,
    pub text_uri_list: Atom,
    pub gnome_copied_files: Atom,
    pub text_plain_utf8: Atom,
    pub text_plain: Atom,
    pub utf8_string: Atom,
    pub targets_atom: Atom,
    pub multiple_atom: Atom,
    active: bool,
    uri_payload: Vec<u8>,
    gnome_payload: Vec<u8>,
    plain_payload: Vec<u8>,
    ignore_wins: Vec<Window>,
    current_target: Option<Window>,
    current_proxy: Option<Window>,
    current_version: u32,
    target_accepts: bool,
    waiting_finish: bool,
    waiting_for_status: bool,
    status_wait_since: Option<Instant>,
    pending_pos: Option<(i32, i32, u32, Atom)>,
    no_more_pos_rect: Option<(i32, i32, i32, i32)>,
    accepted_action: Atom,
    pending_drop: Option<(Window, u32, Instant)>,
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
            xdnd_action_link: intern(b"XdndActionLink")?,
            xdnd_action_list: intern(b"XdndActionList")?,
            xdnd_type_list: intern(b"XdndTypeList")?,
            text_uri_list: intern(b"text/uri-list")?,
            gnome_copied_files: intern(b"x-special/gnome-copied-files")?,
            text_plain_utf8: intern(b"text/plain;charset=utf-8")?,
            text_plain: intern(b"text/plain")?,
            utf8_string: intern(b"UTF8_STRING")?,
            targets_atom: intern(b"TARGETS")?,
            multiple_atom: intern(b"MULTIPLE")?,
            active: false,
            uri_payload: Vec::new(),
            gnome_payload: Vec::new(),
            plain_payload: Vec::new(),
            ignore_wins: Vec::new(),
            current_target: None,
            current_proxy: None,
            current_version: XDND_VERSION,
            target_accepts: false,
            waiting_finish: false,
            waiting_for_status: false,
            status_wait_since: None,
            pending_pos: None,
            no_more_pos_rect: None,
            accepted_action: 0,
            pending_drop: None,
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

    pub fn accepted_action(&self) -> Atom {
        self.accepted_action
    }

    pub fn has_pending_drop(&self) -> bool {
        self.pending_drop.is_some()
    }

    pub fn is_waiting_finish(&self) -> bool {
        self.waiting_finish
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
        self.gnome_payload = format_gnome_copied_files(paths).into_bytes();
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
        self.clear_target_state();
        self.current_version = XDND_VERSION;
        self.waiting_finish = false;
        self.pending_drop = None;
        self.active = !paths.is_empty();

        if self.active {
            let types = [
                self.text_uri_list,
                self.gnome_copied_files,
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
            let actions = [
                self.xdnd_action_copy,
                self.xdnd_action_move,
                self.xdnd_action_link,
            ];
            let _ = conn.change_property32(
                PropMode::REPLACE,
                source_win,
                self.xdnd_action_list,
                AtomEnum::ATOM,
                &actions,
            );
            let _ = conn.set_selection_owner(source_win, self.xdnd_selection, timestamp);
            let owned = timestamp != 0
                && conn
                    .get_selection_owner(self.xdnd_selection)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .is_some_and(|r| r.owner == source_win);
            if !owned {
                let _ =
                    conn.set_selection_owner(source_win, self.xdnd_selection, x11rb::CURRENT_TIME);
            }
            let _ = conn.flush();
        }
    }

    /// Add an auxiliary window (such as a floating drag-ghost popup) to the hit-test ignore list.
    pub fn add_ignore_window(&mut self, win: Window) {
        if win != 0 && !self.ignore_wins.contains(&win) {
            self.ignore_wins.push(win);
        }
    }

    /// Update pointer root coordinates during an active drag using `XdndActionCopy`.
    /// Sends `XdndLeave` / `XdndEnter` / `XdndPosition` (with XDND v5 status flow control)
    /// as the pointer moves across external `XdndAware` windows.
    pub fn update_motion<C: Connection>(
        &mut self,
        conn: &C,
        root: Window,
        source_win: Window,
        root_x: i32,
        root_y: i32,
        timestamp: u32,
    ) -> Option<Window> {
        self.update_motion_with_action(conn, root, source_win, root_x, root_y, timestamp, None)
    }

    /// Update pointer root coordinates during an active drag with an optional action override
    /// (defaults to `XdndActionCopy`).
    ///
    /// Strictly enforces XDND v5 flow control: while awaiting `XdndStatus` from the current
    /// target (< 250 ms), newer positions are coalesced into `pending_pos` instead of flooding
    /// the target (required by Chromium / Electron / Google Drive).
    #[allow(clippy::too_many_arguments)]
    pub fn update_motion_with_action<C: Connection>(
        &mut self,
        conn: &C,
        root: Window,
        source_win: Window,
        root_x: i32,
        root_y: i32,
        timestamp: u32,
        action_override: Option<Atom>,
    ) -> Option<Window> {
        if !self.active {
            return None;
        }
        let action = action_override.unwrap_or(self.xdnd_action_copy);
        let found = self.find_xdnd_target_at(conn, root, root_x, root_y);
        let new_target = found.map(|(w, _, _)| w);

        if new_target != self.current_target {
            if let (Some(old_t), Some(old_p)) = (self.current_target, self.current_proxy) {
                self.send_leave(conn, source_win, old_p, old_t);
            }
            self.clear_target_state();

            if let Some((target, proxy, ver)) = found {
                self.current_target = Some(target);
                self.current_proxy = Some(proxy);
                self.current_version = ver.min(XDND_VERSION);
                self.send_enter(conn, source_win, proxy, target, self.current_version);
            }
        }

        self.dispatch_or_queue_position(conn, source_win, root_x, root_y, timestamp, action);
        self.current_target
    }

    fn dispatch_or_queue_position<C: Connection>(
        &mut self,
        conn: &C,
        source_win: Window,
        root_x: i32,
        root_y: i32,
        timestamp: u32,
        action: Atom,
    ) {
        let (Some(target), Some(proxy)) = (self.current_target, self.current_proxy) else {
            return;
        };

        if self.waiting_for_status
            && self
                .status_wait_since
                .is_some_and(|t| t.elapsed() < XDND_STATUS_TIMEOUT)
        {
            self.pending_pos = Some((root_x, root_y, timestamp, action));
            return;
        }

        if point_in_opt_rect(self.no_more_pos_rect, root_x, root_y) {
            return;
        }

        self.send_position(
            conn, source_win, proxy, target, root_x, root_y, timestamp, action,
        );
    }

    /// Handle incoming `XdndStatus` / `XdndFinished` client messages from the target window.
    ///
    /// Prefer [`Self::handle_client_message_with_conn`] so queued `pending_pos` and deferred
    /// `pending_drop` dispatches execute immediately upon receiving `XdndStatus`.
    pub fn handle_client_message(&mut self, ev: &ClientMessageEvent) -> bool {
        let d = ev.data.as_data32();
        if ev.type_ == self.xdnd_status {
            let _ = self.apply_status(d);
            return true;
        }
        if ev.type_ == self.xdnd_finished {
            self.apply_finished(d);
            return true;
        }
        false
    }

    /// Handle incoming `XdndStatus` / `XdndFinished` client messages with a live X11 connection,
    /// immediately finalizing any deferred `pending_drop` or flushing any coalesced `pending_pos`.
    pub fn handle_client_message_with_conn<C: Connection>(
        &mut self,
        conn: &C,
        source_win: Window,
        ev: &ClientMessageEvent,
    ) -> bool {
        let d = ev.data.as_data32();
        if ev.type_ == self.xdnd_status {
            if self.apply_status(d) {
                if let Some((sw, ts, _)) = self.pending_drop.take() {
                    if let (Some(target), Some(proxy)) = (self.current_target, self.current_proxy) {
                        if self.target_accepts {
                            self.send_drop(conn, sw, proxy, target, ts);
                            self.waiting_finish = true;
                        } else {
                            self.send_leave(conn, sw, proxy, target);
                            self.clear_target_state();
                            self.waiting_finish = false;
                        }
                    } else {
                        self.clear_target_state();
                        self.waiting_finish = false;
                    }
                } else if self.active {
                    if let Some((px, py, pts, act)) = self.pending_pos.take() {
                        if !point_in_opt_rect(self.no_more_pos_rect, px, py) {
                            if let (Some(target), Some(proxy)) =
                                (self.current_target, self.current_proxy)
                            {
                                self.send_position(
                                    conn, source_win, proxy, target, px, py, pts, act,
                                );
                            }
                        }
                    }
                }
            }
            return true;
        }
        if ev.type_ == self.xdnd_finished {
            self.apply_finished(d);
            return true;
        }
        false
    }

    fn apply_status(&mut self, d: [u32; 5]) -> bool {
        let matches = self.current_target == Some(d[0])
            || self.current_proxy == Some(d[0])
            || (d[0] == 0 && self.current_target.is_some());
        if !matches {
            return false;
        }
        self.waiting_for_status = false;
        self.status_wait_since = None;
        self.target_accepts = (d[1] & 1) != 0;
        let wants_pos = (d[1] & 2) != 0;
        self.accepted_action = d[4];

        let rx = ((d[2] >> 16) & 0xffff) as u16 as i16 as i32;
        let ry = (d[2] & 0xffff) as u16 as i16 as i32;
        let rw = ((d[3] >> 16) & 0xffff) as u16 as i32;
        let rh = (d[3] & 0xffff) as u16 as i32;
        self.no_more_pos_rect = if !wants_pos && rw > 0 && rh > 0 {
            Some((rx, ry, rw, rh))
        } else {
            None
        };
        true
    }

    fn apply_finished(&mut self, d: [u32; 5]) {
        let matches = self.current_target.is_none()
            || self.current_target == Some(d[0])
            || self.current_proxy == Some(d[0])
            || d[0] == 0;
        if matches {
            self.waiting_finish = false;
            self.pending_drop = None;
            self.active = false;
            self.clear_target_state();
        }
    }

    /// Expire a deferred `pending_drop` if the target failed to answer with `XdndStatus`
    /// within 250 ms. Sends `XdndLeave`, clears target state, and returns `true` if finalized.
    pub fn poll_pending_drop<C: Connection>(&mut self, conn: &C) -> bool {
        let expired = self
            .pending_drop
            .is_some_and(|(_, _, since)| since.elapsed() >= XDND_STATUS_TIMEOUT);
        if !expired {
            return false;
        }
        if let Some((sw, _, _)) = self.pending_drop.take() {
            if let (Some(target), Some(proxy)) = (self.current_target, self.current_proxy) {
                self.send_leave(conn, sw, proxy, target);
            }
            self.clear_target_state();
            self.waiting_finish = false;
            return true;
        }
        false
    }

    fn write_selection_target<C: Connection>(
        &self,
        conn: &C,
        requestor: Window,
        target: Atom,
        prop: Atom,
    ) -> bool {
        if target == self.targets_atom {
            let targets = [
                self.targets_atom,
                self.multiple_atom,
                self.text_uri_list,
                self.gnome_copied_files,
                self.text_plain_utf8,
                self.utf8_string,
                self.text_plain,
                u32::from(AtomEnum::STRING),
            ];
            conn.change_property32(PropMode::REPLACE, requestor, prop, AtomEnum::ATOM, &targets)
                .is_ok()
        } else if target == self.text_uri_list {
            conn.change_property8(
                PropMode::REPLACE,
                requestor,
                prop,
                self.text_uri_list,
                &self.uri_payload,
            )
            .is_ok()
        } else if target == self.gnome_copied_files {
            conn.change_property8(
                PropMode::REPLACE,
                requestor,
                prop,
                self.gnome_copied_files,
                &self.gnome_payload,
            )
            .is_ok()
        } else if target == self.text_plain_utf8
            || target == self.utf8_string
            || target == self.text_plain
            || target == u32::from(AtomEnum::STRING)
        {
            conn.change_property8(PropMode::REPLACE, requestor, prop, target, &self.plain_payload)
                .is_ok()
        } else {
            false
        }
    }

    /// Serve incoming `SelectionRequest` events for `XdndSelection` (`TARGETS`,
    /// `text/uri-list`, `x-special/gnome-copied-files`, plain/UTF-8 text, and ICCCM `MULTIPLE`).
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

        if req.target == self.multiple_atom {
            if req.property != x11rb::NONE {
                if let Ok(Ok(rep)) = conn
                    .get_property(false, req.requestor, req.property, AtomEnum::ANY, 0, 1024)
                    .map(|c| c.reply())
                {
                    if let Some(it) = rep.value32() {
                        let mut pairs: Vec<u32> = it.collect();
                        for chunk in pairs.as_chunks_mut::<2>().0.iter_mut() {
                            let t = chunk[0];
                            let p = chunk[1];
                            let pair_ok = t != x11rb::NONE
                                && p != x11rb::NONE
                                && t != self.multiple_atom
                                && self.write_selection_target(conn, req.requestor, t, p);
                            if !pair_ok {
                                chunk[1] = x11rb::NONE;
                            }
                        }
                        let prop_type = if rep.type_ != x11rb::NONE {
                            rep.type_
                        } else {
                            u32::from(AtomEnum::ATOM)
                        };
                        ok = conn
                            .change_property32(
                                PropMode::REPLACE,
                                req.requestor,
                                req.property,
                                prop_type,
                                &pairs,
                            )
                            .is_ok();
                    }
                }
            }
        } else {
            ok = self.write_selection_target(conn, req.requestor, req.target, prop);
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

    /// Complete the drag on button release: sends `XdndDrop` if hovering an accepting external
    /// target, defers cleanly via `pending_drop` if awaiting an in-flight `XdndStatus`
    /// (returning `true` in both cases so the caller does not also perform a local move), or
    /// sends `XdndLeave` if not accepted.
    pub fn finish_drop<C: Connection>(
        &mut self,
        conn: &C,
        source_win: Window,
        timestamp: u32,
    ) -> bool {
        if !self.active {
            return false;
        }
        if self.waiting_for_status && !self.target_accepts && self.current_target.is_some() {
            self.pending_drop = Some((source_win, timestamp, Instant::now()));
            self.active = false;
            self.pending_pos = None;
            return true;
        }

        let dispatched = if let (Some(target), Some(proxy)) =
            (self.current_target, self.current_proxy)
        {
            if self.target_accepts {
                self.send_drop(conn, source_win, proxy, target, timestamp);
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
        self.pending_pos = None;
        if !dispatched {
            self.clear_target_state();
        }
        dispatched
    }

    /// Cancel an in-progress drag (e.g. Escape key) and notify any hovered target via `XdndLeave`.
    ///
    /// Never sends a spurious `XdndLeave` once `XdndDrop` has been dispatched (`waiting_finish`).
    pub fn cancel<C: Connection>(&mut self, conn: &C, source_win: Window) {
        if self.waiting_finish {
            self.active = false;
            self.pending_pos = None;
            return;
        }
        if self.active || self.pending_drop.is_some() {
            if let (Some(target), Some(proxy)) = (self.current_target, self.current_proxy) {
                self.send_leave(conn, source_win, proxy, target);
            }
        }
        self.active = false;
        self.pending_drop = None;
        self.clear_target_state();
    }

    fn clear_target_state(&mut self) {
        self.current_target = None;
        self.current_proxy = None;
        self.target_accepts = false;
        self.waiting_for_status = false;
        self.status_wait_since = None;
        self.pending_pos = None;
        self.no_more_pos_rect = None;
        self.accepted_action = 0;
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
                self.gnome_copied_files,
                self.text_plain_utf8,
            ],
        );
        let _ = conn.send_event(false, proxy, EventMask::NO_EVENT, msg);
        let _ = conn.flush();
    }

    #[allow(clippy::too_many_arguments)]
    fn send_position<C: Connection>(
        &mut self,
        conn: &C,
        source_win: Window,
        proxy: Window,
        target: Window,
        root_x: i32,
        root_y: i32,
        timestamp: u32,
        action: Atom,
    ) {
        let packed = pack_coords(root_x, root_y);
        let msg = ClientMessageEvent::new(
            32,
            target,
            self.xdnd_position,
            [source_win, 0, packed, timestamp, action],
        );
        let _ = conn.send_event(false, proxy, EventMask::NO_EVENT, msg);
        let _ = conn.flush();
        self.waiting_for_status = true;
        self.status_wait_since = Some(Instant::now());
        self.pending_pos = None;
    }

    fn send_drop<C: Connection>(
        &self,
        conn: &C,
        source_win: Window,
        proxy: Window,
        target: Window,
        timestamp: u32,
    ) {
        let msg = ClientMessageEvent::new(
            32,
            target,
            self.xdnd_drop,
            [source_win, 0, timestamp, 0, 0],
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
            let bw = i32::from(geom.border_width);
            let cx = parent_rx + i32::from(geom.x);
            let cy = parent_ry + i32::from(geom.y);
            let cw = i32::from(geom.width);
            let ch = i32::from(geom.height);
            let outer_w = cw + 2 * bw;
            let outer_h = ch + 2 * bw;
            if rx < cx || rx >= cx + outer_w || ry < cy || ry >= cy + outer_h {
                continue;
            }
            let inner_x = cx + bw;
            let inner_y = cy + bw;
            if !point_in_window_shape(conn, child, rx - inner_x, ry - inner_y) {
                continue;
            }
            // Check XdndAware BEFORE skipping InputOnly so Taskbar's InputOnly
            // autohide_sensor (which advertises XdndAware) still matches!
            if let Some((proxy, ver)) = self.check_xdnd_aware(conn, child) {
                return Some((child, proxy, ver));
            }
            // Non-XdndAware InputOnly windows (e.g. nfua-wm resize grips, nfua-edge-grab
            // strips) must never occlude Chrome or other apps underneath.
            if attrs.class == WindowClass::INPUT_ONLY {
                continue;
            }
            if let Some(hit) =
                self.find_xdnd_target_rec(conn, child, inner_x, inner_y, rx, ry, depth + 1)
            {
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
        if !decoded.is_empty() && !decoded.contains(&0) {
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
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::io::IoSlice;
    use x11rb::connection::{
        BufWithFds, DiscardMode, RawEventAndSeqNumber, ReplyOrError, RequestConnection,
        RequestKind, SequenceNumber,
    };
    use x11rb::cookie::{Cookie, CookieWithFds, VoidCookie};
    use x11rb::errors::{ConnectionError, ParseError, ReplyOrIdError};
    use x11rb::protocol::xproto::Setup;
    use x11rb::protocol::Event;
    use x11rb::utils::RawFdContainer;
    use x11rb::x11_utils::{ExtensionInformation, TryParse, TryParseFd, X11Error};

    /// Lightweight in-memory X11 connection mock capturing `SendEvent` (`ClientMessageEvent`),
    /// `ChangeProperty`, and serving canned `GetProperty` replies so XDND v5 state machines can
    /// be verified deterministically without an X server.
    /// A `ChangeProperty` the mock saw: `(window, property, type, format, data)`.
    type ChangedProp = (Window, Atom, Atom, u8, Vec<u8>);
    /// A stored property value: `(type, format, data)`.
    type PropValue = (Atom, u8, Vec<u8>);

    struct MockConn {
        seq: RefCell<SequenceNumber>,
        sent_client_msgs: RefCell<Vec<(Window, ClientMessageEvent)>>,
        sent_selection_notifies: RefCell<Vec<SelectionNotifyEvent>>,
        changed_props: RefCell<Vec<ChangedProp>>,
        props: RefCell<HashMap<(Window, Atom), PropValue>>,
        reply_queue: RefCell<HashMap<SequenceNumber, Vec<u8>>>,
        selection_owners: RefCell<HashMap<Atom, Window>>,
    }

    impl MockConn {
        fn new() -> Self {
            Self {
                seq: RefCell::new(1),
                sent_client_msgs: RefCell::new(Vec::new()),
                sent_selection_notifies: RefCell::new(Vec::new()),
                changed_props: RefCell::new(Vec::new()),
                props: RefCell::new(HashMap::new()),
                reply_queue: RefCell::new(HashMap::new()),
                selection_owners: RefCell::new(HashMap::new()),
            }
        }

        fn set_prop(&self, win: Window, prop: Atom, ty: Atom, format: u8, data: Vec<u8>) {
            self.props.borrow_mut().insert((win, prop), (ty, format, data));
        }

        fn take_client_msgs(&self) -> Vec<(Window, ClientMessageEvent)> {
            std::mem::take(&mut *self.sent_client_msgs.borrow_mut())
        }

        fn take_selection_notifies(&self) -> Vec<SelectionNotifyEvent> {
            std::mem::take(&mut *self.sent_selection_notifies.borrow_mut())
        }

        fn flatten(bufs: &[IoSlice<'_>]) -> Vec<u8> {
            let mut out = Vec::new();
            for b in bufs {
                out.extend_from_slice(b);
            }
            out
        }

        fn build_get_property_reply(seq: u16, ty: Atom, format: u8, data: &[u8]) -> Vec<u8> {
            let pad = (4 - (data.len() % 4)) % 4;
            let len_words = ((data.len() + pad) / 4) as u32;
            let value_len = match format {
                8 => data.len() as u32,
                16 => (data.len() / 2) as u32,
                32 => (data.len() / 4) as u32,
                _ => 0,
            };
            let mut rep = Vec::with_capacity(32 + data.len() + pad);
            rep.push(1); // Reply
            rep.push(format);
            rep.extend_from_slice(&seq.to_ne_bytes());
            rep.extend_from_slice(&len_words.to_ne_bytes());
            rep.extend_from_slice(&ty.to_ne_bytes());
            rep.extend_from_slice(&0u32.to_ne_bytes()); // bytes_after
            rep.extend_from_slice(&value_len.to_ne_bytes());
            rep.extend_from_slice(&[0u8; 12]);
            rep.extend_from_slice(data);
            rep.extend(std::iter::repeat_n(0u8, pad));
            rep
        }

        fn build_get_selection_owner_reply(seq: u16, owner: Window) -> Vec<u8> {
            let mut rep = Vec::with_capacity(32);
            rep.push(1);
            rep.push(0);
            rep.extend_from_slice(&seq.to_ne_bytes());
            rep.extend_from_slice(&0u32.to_ne_bytes());
            rep.extend_from_slice(&owner.to_ne_bytes());
            rep.extend_from_slice(&[0u8; 20]);
            rep
        }

        fn record_void_req(&self, raw: &[u8]) {
            if raw.len() < 4 {
                return;
            }
            match raw[0] {
                // ChangeProperty (opcode 18)
                18 if raw.len() >= 24 => {
                    let win = u32::from_ne_bytes(raw[4..8].try_into().unwrap());
                    let prop = u32::from_ne_bytes(raw[8..12].try_into().unwrap());
                    let ty = u32::from_ne_bytes(raw[12..16].try_into().unwrap());
                    let format = raw[16];
                    let data_len = u32::from_ne_bytes(raw[20..24].try_into().unwrap()) as usize;
                    let byte_len = match format {
                        8 => data_len,
                        16 => data_len * 2,
                        32 => data_len * 4,
                        _ => 0,
                    };
                    let data = raw[24..raw.len().min(24 + byte_len)].to_vec();
                    self.props.borrow_mut().insert((win, prop), (ty, format, data.clone()));
                    self.changed_props
                        .borrow_mut()
                        .push((win, prop, ty, format, data));
                }
                // DeleteProperty (opcode 19)
                19 if raw.len() >= 12 => {
                    let win = u32::from_ne_bytes(raw[4..8].try_into().unwrap());
                    let prop = u32::from_ne_bytes(raw[8..12].try_into().unwrap());
                    self.props.borrow_mut().remove(&(win, prop));
                }
                // SetSelectionOwner (opcode 22)
                22 if raw.len() >= 16 => {
                    let owner = u32::from_ne_bytes(raw[4..8].try_into().unwrap());
                    let sel = u32::from_ne_bytes(raw[8..12].try_into().unwrap());
                    self.selection_owners.borrow_mut().insert(sel, owner);
                }
                // SendEvent (opcode 25)
                25 if raw.len() >= 44 => {
                    let dest = u32::from_ne_bytes(raw[4..8].try_into().unwrap());
                    let ev_bytes = &raw[12..44];
                    let resp_type = ev_bytes[0] & 0x7f;
                    if resp_type == x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT {
                        if let Ok((cm, _)) = ClientMessageEvent::try_parse(ev_bytes) {
                            self.sent_client_msgs.borrow_mut().push((dest, cm));
                        }
                    } else if resp_type == x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT {
                        if let Ok((sn, _)) = SelectionNotifyEvent::try_parse(ev_bytes) {
                            self.sent_selection_notifies.borrow_mut().push(sn);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    impl RequestConnection for MockConn {
        type Buf = Vec<u8>;

        fn send_request_with_reply<R: TryParse>(
            &self,
            bufs: &[IoSlice<'_>],
            _fds: Vec<RawFdContainer>,
        ) -> Result<Cookie<'_, Self, R>, ConnectionError> {
            let mut seq_ref = self.seq.borrow_mut();
            let seq = *seq_ref;
            *seq_ref += 1;
            drop(seq_ref);

            let raw = Self::flatten(bufs);
            if !raw.is_empty() {
                match raw[0] {
                    // GetProperty (opcode 20)
                    20 if raw.len() >= 24 => {
                        let delete = raw[1] != 0;
                        let win = u32::from_ne_bytes(raw[4..8].try_into().unwrap());
                        let prop = u32::from_ne_bytes(raw[8..12].try_into().unwrap());
                        let entry = if delete {
                            self.props.borrow_mut().remove(&(win, prop))
                        } else {
                            self.props.borrow().get(&(win, prop)).cloned()
                        };
                        let rep = match entry {
                            Some((ty, fmt, data)) => {
                                Self::build_get_property_reply(seq as u16, ty, fmt, &data)
                            }
                            None => Self::build_get_property_reply(seq as u16, 0, 0, &[]),
                        };
                        self.reply_queue.borrow_mut().insert(seq, rep);
                    }
                    // GetSelectionOwner (opcode 23)
                    23 if raw.len() >= 8 => {
                        let sel = u32::from_ne_bytes(raw[4..8].try_into().unwrap());
                        let owner = *self.selection_owners.borrow().get(&sel).unwrap_or(&0);
                        let rep = Self::build_get_selection_owner_reply(seq as u16, owner);
                        self.reply_queue.borrow_mut().insert(seq, rep);
                    }
                    _ => {}
                }
            }
            Ok(Cookie::new(self, seq))
        }

        fn send_request_with_reply_with_fds<R: TryParseFd>(
            &self,
            _bufs: &[IoSlice<'_>],
            _fds: Vec<RawFdContainer>,
        ) -> Result<CookieWithFds<'_, Self, R>, ConnectionError> {
            Err(ConnectionError::UnsupportedExtension)
        }

        fn send_request_without_reply(
            &self,
            bufs: &[IoSlice<'_>],
            _fds: Vec<RawFdContainer>,
        ) -> Result<VoidCookie<'_, Self>, ConnectionError> {
            let mut seq_ref = self.seq.borrow_mut();
            let seq = *seq_ref;
            *seq_ref += 1;
            drop(seq_ref);

            let raw = Self::flatten(bufs);
            self.record_void_req(&raw);
            Ok(VoidCookie::new(self, seq))
        }

        fn discard_reply(&self, sequence: SequenceNumber, _kind: RequestKind, _mode: DiscardMode) {
            self.reply_queue.borrow_mut().remove(&sequence);
        }

        fn prefetch_extension_information(
            &self,
            _extension_name: &'static str,
        ) -> Result<(), ConnectionError> {
            Ok(())
        }

        fn extension_information(
            &self,
            _extension_name: &'static str,
        ) -> Result<Option<ExtensionInformation>, ConnectionError> {
            Ok(None)
        }

        fn wait_for_reply_or_raw_error(
            &self,
            sequence: SequenceNumber,
        ) -> Result<ReplyOrError<Self::Buf>, ConnectionError> {
            self.reply_queue
                .borrow_mut()
                .remove(&sequence)
                .map(ReplyOrError::Reply)
                .ok_or(ConnectionError::UnsupportedExtension)
        }

        fn wait_for_reply(
            &self,
            sequence: SequenceNumber,
        ) -> Result<Option<Self::Buf>, ConnectionError> {
            Ok(self.reply_queue.borrow_mut().remove(&sequence))
        }

        fn wait_for_reply_with_fds_raw(
            &self,
            _sequence: SequenceNumber,
        ) -> Result<ReplyOrError<BufWithFds<Self::Buf>, Self::Buf>, ConnectionError> {
            Err(ConnectionError::UnsupportedExtension)
        }

        fn check_for_raw_error(
            &self,
            _sequence: SequenceNumber,
        ) -> Result<Option<Self::Buf>, ConnectionError> {
            Ok(None)
        }

        fn prefetch_maximum_request_bytes(&self) {}

        fn maximum_request_bytes(&self) -> usize {
            65536
        }

        fn parse_error(&self, _error: &[u8]) -> Result<X11Error, ParseError> {
            Err(ParseError::InvalidValue)
        }

        fn parse_event(&self, _event: &[u8]) -> Result<Event, ParseError> {
            Err(ParseError::InvalidValue)
        }
    }

    impl Connection for MockConn {
        fn wait_for_raw_event_with_sequence(
            &self,
        ) -> Result<RawEventAndSeqNumber<Self::Buf>, ConnectionError> {
            Err(ConnectionError::UnsupportedExtension)
        }

        fn poll_for_raw_event_with_sequence(
            &self,
        ) -> Result<Option<RawEventAndSeqNumber<Self::Buf>>, ConnectionError> {
            Ok(None)
        }

        fn flush(&self) -> Result<(), ConnectionError> {
            Ok(())
        }

        fn setup(&self) -> &Setup {
            unimplemented!("setup() not used in MockConn tests")
        }

        fn generate_id(&self) -> Result<u32, ReplyOrIdError> {
            Ok(1)
        }
    }

    fn make_test_source() -> XdndSource {
        XdndSource {
            xdnd_aware: 100,
            xdnd_proxy: 101,
            xdnd_enter: 102,
            xdnd_position: 103,
            xdnd_status: 104,
            xdnd_leave: 105,
            xdnd_drop: 106,
            xdnd_finished: 107,
            xdnd_selection: 108,
            xdnd_action_copy: 109,
            xdnd_action_move: 110,
            xdnd_action_link: 111,
            xdnd_action_list: 112,
            xdnd_type_list: 113,
            text_uri_list: 114,
            gnome_copied_files: 115,
            text_plain_utf8: 116,
            text_plain: 117,
            utf8_string: 118,
            targets_atom: 119,
            multiple_atom: 120,
            active: false,
            uri_payload: Vec::new(),
            gnome_payload: Vec::new(),
            plain_payload: Vec::new(),
            ignore_wins: Vec::new(),
            current_target: None,
            current_proxy: None,
            current_version: XDND_VERSION,
            target_accepts: false,
            waiting_finish: false,
            waiting_for_status: false,
            status_wait_since: None,
            pending_pos: None,
            no_more_pos_rect: None,
            accepted_action: 0,
            pending_drop: None,
        }
    }

    fn make_test_target() -> XdndTarget {
        XdndTarget {
            xdnd_aware: 100,
            xdnd_enter: 102,
            xdnd_position: 103,
            xdnd_status: 104,
            xdnd_leave: 105,
            xdnd_drop: 106,
            xdnd_finished: 107,
            xdnd_selection: 108,
            xdnd_action_copy: 109,
            xdnd_action_move: 110,
            xdnd_type_list: 113,
            text_uri_list: 114,
            gnome_copied_files: 115,
            incr_atom: 121,
            xfer_prop: 122,
            source: None,
            accepts_uri_list: false,
            accepted_type: None,
            negotiated_action: 109,
            version: XDND_VERSION,
            incr_active: false,
            incr_prop: x11rb::NONE,
            incr_target: x11rb::NONE,
            incr_source: None,
            incr_buf: Vec::new(),
        }
    }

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

    #[test]
    fn test_parse_uri_list_rejects_percent_encoded_nul() {
        let raw = "file:///tmp/safe.txt\r\nfile:///tmp/bad%00name.txt\r\nfile:///tmp/ok2.txt\r\n";
        let paths = parse_uri_list(raw);
        assert_eq!(
            paths,
            vec![PathBuf::from("/tmp/safe.txt"), PathBuf::from("/tmp/ok2.txt")]
        );
    }

    #[test]
    fn test_gnome_copied_files_format_and_parse() {
        let input = vec![
            PathBuf::from("/tmp/my file.png"),
            PathBuf::from("/home/user/Привіт.jpg"),
        ];
        let formatted = format_gnome_copied_files(&input);
        assert!(formatted.starts_with("copy\nfile://"));
        assert!(!formatted.contains('\r'));
        assert_eq!(
            formatted,
            "copy\nfile:///tmp/my%20file.png\nfile:///home/user/%D0%9F%D1%80%D0%B8%D0%B2%D1%96%D1%82.jpg"
        );
        assert_eq!(parse_gnome_copied_files(&formatted), input);

        // Also strip leading "cut" header cleanly
        let cut = "cut\nfile:///tmp/a%20b.txt\nfile:///tmp/c.txt\n";
        assert_eq!(
            parse_gnome_copied_files(cut),
            vec![PathBuf::from("/tmp/a b.txt"), PathBuf::from("/tmp/c.txt")]
        );
    }

    #[test]
    fn test_xdnd_position_flow_control_queues_and_flushes_on_status() {
        let conn = MockConn::new();
        let mut src = make_test_source();
        let source_win: Window = 500;
        let target_win: Window = 900;

        src.begin(
            &conn,
            source_win,
            &[PathBuf::from("/tmp/photo.png")],
            vec![source_win],
            1234,
        );
        src.current_target = Some(target_win);
        src.current_proxy = Some(target_win);

        // First motion sends XdndPosition and enters waiting_for_status.
        src.dispatch_or_queue_position(&conn, source_win, 100, 200, 10, src.xdnd_action_copy);
        let msgs = conn.take_client_msgs();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].1.type_, src.xdnd_position);
        assert_eq!(msgs[0].1.data.as_data32()[2], pack_coords(100, 200));
        assert!(src.waiting_for_status);

        // Rapid follow-up motions while waiting_for_status MUST NOT flood Chromium;
        // only the latest coalesced position is retained in pending_pos.
        src.dispatch_or_queue_position(&conn, source_win, 110, 210, 11, src.xdnd_action_copy);
        src.dispatch_or_queue_position(&conn, source_win, 125, 225, 12, src.xdnd_action_move);
        assert!(
            conn.take_client_msgs().is_empty(),
            "must not send XdndPosition before XdndStatus arrives"
        );
        assert_eq!(
            src.pending_pos,
            Some((125, 225, 12, src.xdnd_action_move))
        );

        // Once XdndStatus arrives (accept=1, wants_pos=1), coalesced pending_pos flushes once.
        let status = ClientMessageEvent::new(
            32,
            source_win,
            src.xdnd_status,
            [target_win, 0x3, 0, 0, src.xdnd_action_copy],
        );
        assert!(src.handle_client_message_with_conn(&conn, source_win, &status));
        assert!(src.target_accepts());
        assert_eq!(src.accepted_action(), src.xdnd_action_copy);
        assert!(src.waiting_for_status);
        assert!(src.pending_pos.is_none());

        let flushed = conn.take_client_msgs();
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].1.type_, src.xdnd_position);
        assert_eq!(flushed[0].1.data.as_data32()[2], pack_coords(125, 225));
        assert_eq!(flushed[0].1.data.as_data32()[4], src.xdnd_action_move);

        // XdndStatus with wants_pos=0 and a non-empty rect suppresses redundant motion inside rect.
        let status_rect = ClientMessageEvent::new(
            32,
            source_win,
            src.xdnd_status,
            [
                target_win,
                0x1, // accept=1, wants_pos=0
                pack_coords(100, 200),
                pack_coords(50, 50),
                src.xdnd_action_copy,
            ],
        );
        assert!(src.handle_client_message_with_conn(&conn, source_win, &status_rect));
        assert!(!src.waiting_for_status);
        assert_eq!(src.no_more_pos_rect, Some((100, 200, 50, 50)));

        src.dispatch_or_queue_position(&conn, source_win, 120, 220, 13, src.xdnd_action_copy);
        assert!(conn.take_client_msgs().is_empty());

        // Moving outside no_more_pos_rect resumes sending XdndPosition.
        src.dispatch_or_queue_position(&conn, source_win, 200, 300, 14, src.xdnd_action_copy);
        let resumed = conn.take_client_msgs();
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].1.type_, src.xdnd_position);
    }

    #[test]
    fn test_finish_drop_defers_while_waiting_for_status_and_dispatches_on_accept() {
        let conn = MockConn::new();
        let mut src = make_test_source();
        let source_win: Window = 500;
        let target_win: Window = 900;

        src.begin(
            &conn,
            source_win,
            &[PathBuf::from("/tmp/doc.pdf")],
            vec![source_win],
            42,
        );
        src.current_target = Some(target_win);
        src.current_proxy = Some(target_win);
        src.dispatch_or_queue_position(&conn, source_win, 300, 300, 50, src.xdnd_action_copy);
        let _ = conn.take_client_msgs();

        // User releases mouse before target replied XdndStatus -> defer via pending_drop!
        assert!(src.finish_drop(&conn, source_win, 55));
        assert!(!src.is_active());
        assert!(src.has_pending_drop());
        assert!(!src.is_waiting_finish());
        assert!(
            conn.take_client_msgs().is_empty(),
            "must wait for XdndStatus before sending XdndDrop"
        );

        // Target replies XdndStatus(accept=1) -> immediately dispatches XdndDrop!
        let status = ClientMessageEvent::new(
            32,
            source_win,
            src.xdnd_status,
            [target_win, 0x3, 0, 0, src.xdnd_action_copy],
        );
        assert!(src.handle_client_message_with_conn(&conn, source_win, &status));
        assert!(!src.has_pending_drop());
        assert!(src.is_waiting_finish());

        let msgs = conn.take_client_msgs();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].0, target_win);
        assert_eq!(msgs[0].1.type_, src.xdnd_drop);
        assert_eq!(msgs[0].1.data.as_data32()[0], source_win);
        assert_eq!(msgs[0].1.data.as_data32()[2], 55);
    }

    #[test]
    fn test_poll_pending_drop_expires_after_timeout_with_leave() {
        let conn = MockConn::new();
        let mut src = make_test_source();
        let source_win: Window = 500;
        let target_win: Window = 900;

        src.current_target = Some(target_win);
        src.current_proxy = Some(target_win);
        src.pending_drop = Some((
            source_win,
            77,
            Instant::now() - Duration::from_millis(300),
        ));

        assert!(src.poll_pending_drop(&conn));
        assert!(!src.has_pending_drop());
        assert_eq!(src.current_target(), None);

        let msgs = conn.take_client_msgs();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].1.type_, src.xdnd_leave);
    }

    #[test]
    fn test_cancel_while_waiting_finish_does_not_send_spurious_leave() {
        let conn = MockConn::new();
        let mut src = make_test_source();
        let source_win: Window = 500;
        let target_win: Window = 900;

        src.begin(
            &conn,
            source_win,
            &[PathBuf::from("/tmp/img.png")],
            vec![source_win],
            99,
        );
        src.current_target = Some(target_win);
        src.current_proxy = Some(target_win);
        src.target_accepts = true;

        assert!(src.finish_drop(&conn, source_win, 100));
        assert!(src.is_waiting_finish());
        let drop_msgs = conn.take_client_msgs();
        assert_eq!(drop_msgs.len(), 1);
        assert_eq!(drop_msgs[0].1.type_, src.xdnd_drop);

        // Calling cancel() while waiting_finish MUST NOT send XdndLeave!
        src.cancel(&conn, source_win);
        assert!(
            conn.take_client_msgs().is_empty(),
            "cancel() while waiting_finish must never emit spurious XdndLeave"
        );
        assert!(src.is_waiting_finish());

        // XdndFinished completes and clears state cleanly.
        let fin = ClientMessageEvent::new(
            32,
            source_win,
            src.xdnd_finished,
            [target_win, 1, src.xdnd_action_copy, 0, 0],
        );
        assert!(src.handle_client_message_with_conn(&conn, source_win, &fin));
        assert!(!src.is_waiting_finish());
        assert_eq!(src.current_target(), None);
    }

    #[test]
    fn test_selection_request_serves_gnome_and_multiple() {
        let conn = MockConn::new();
        let mut src = make_test_source();
        let source_win: Window = 500;
        let req_win: Window = 901;

        src.begin(
            &conn,
            source_win,
            &[PathBuf::from("/tmp/a b.txt")],
            vec![source_win],
            10,
        );

        // Request x-special/gnome-copied-files directly
        let req = SelectionRequestEvent {
            response_type: x11rb::protocol::xproto::SELECTION_REQUEST_EVENT,
            sequence: 0,
            time: 10,
            owner: source_win,
            requestor: req_win,
            selection: src.xdnd_selection,
            target: src.gnome_copied_files,
            property: 200,
        };
        assert!(src.handle_selection_request(&conn, &req));
        let notifies = conn.take_selection_notifies();
        assert_eq!(notifies.len(), 1);
        assert_eq!(notifies[0].property, 200);
        let (_, _, gnome_bytes) = conn.props.borrow().get(&(req_win, 200)).unwrap().clone();
        assert_eq!(gnome_bytes, b"copy\nfile:///tmp/a%20b.txt");

        // Request ICCCM MULTIPLE with [text/uri-list -> 201, unsupported -> 202]
        let mut pair_bytes = Vec::new();
        for atom in [src.text_uri_list, 201u32, 9999u32, 202u32] {
            pair_bytes.extend_from_slice(&atom.to_ne_bytes());
        }
        conn.set_prop(req_win, 205, u32::from(AtomEnum::ATOM), 32, pair_bytes);
        let multi_req = SelectionRequestEvent {
            response_type: x11rb::protocol::xproto::SELECTION_REQUEST_EVENT,
            sequence: 0,
            time: 11,
            owner: source_win,
            requestor: req_win,
            selection: src.xdnd_selection,
            target: src.multiple_atom,
            property: 205,
        };
        assert!(src.handle_selection_request(&conn, &multi_req));
        let notifies = conn.take_selection_notifies();
        assert_eq!(notifies.len(), 1);
        assert_eq!(notifies[0].property, 205);

        let (_, _, uri_bytes) = conn.props.borrow().get(&(req_win, 201)).unwrap().clone();
        assert_eq!(uri_bytes, b"file:///tmp/a%20b.txt\r\n");

        // Unsupported pair must have its property atom zeroed to NONE in property 205.
        let (_, _, updated_pairs) = conn.props.borrow().get(&(req_win, 205)).unwrap().clone();
        let atoms: Vec<u32> = updated_pairs
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_ne_bytes(*c))
            .collect();
        assert_eq!(atoms, vec![src.text_uri_list, 201, 9999, x11rb::NONE]);
    }

    #[test]
    fn test_xdnd_target_status_flags_action_negotiation_and_gnome_fallback() {
        let conn = MockConn::new();
        let mut target = make_test_target();
        let win: Window = 700;
        let src_win: Window = 800;

        // 1. Source offers only unsupported types -> XdndStatus flags must be 0x2 (wants_pos=1, accept=0)
        let enter_bad = ClientMessageEvent::new(32, win, target.xdnd_enter, [src_win, 5 << 24, 999, 0, 0]);
        assert_eq!(target.handle_client_message(&conn, win, &enter_bad), XdndEvent::None);

        let pos_bad = ClientMessageEvent::new(
            32,
            win,
            target.xdnd_position,
            [src_win, 0, pack_coords(50, 60), 1, target.xdnd_action_copy],
        );
        assert_eq!(
            target.handle_client_message(&conn, win, &pos_bad),
            XdndEvent::Hover {
                root_x: 50,
                root_y: 60
            }
        );
        let msgs = conn.take_client_msgs();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].1.type_, target.xdnd_status);
        assert_eq!(msgs[0].1.data.as_data32()[1], 0x2);
        assert_eq!(msgs[0].1.data.as_data32()[4], 0);

        // 2. Source offers x-special/gnome-copied-files in XdndTypeList (no text/uri-list) + Move action
        let mut type_list = Vec::new();
        for a in [999u32, target.gnome_copied_files] {
            type_list.extend_from_slice(&a.to_ne_bytes());
        }
        conn.set_prop(src_win, target.xdnd_type_list, u32::from(AtomEnum::ATOM), 32, type_list);

        let enter_gnome = ClientMessageEvent::new(
            32,
            win,
            target.xdnd_enter,
            [src_win, (5 << 24) | 1, 999, 0, 0],
        );
        assert_eq!(target.handle_client_message(&conn, win, &enter_gnome), XdndEvent::None);

        let pos_move = ClientMessageEvent::new(
            32,
            win,
            target.xdnd_position,
            [src_win, 0, pack_coords(80, 90), 2, target.xdnd_action_move],
        );
        assert_eq!(
            target.handle_client_message(&conn, win, &pos_move),
            XdndEvent::Hover {
                root_x: 80,
                root_y: 90
            }
        );
        let msgs = conn.take_client_msgs();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].1.data.as_data32()[1], 0x3);
        assert_eq!(msgs[0].1.data.as_data32()[4], target.xdnd_action_move);

        // 3. Deliver INCR payload across two chunks + terminating empty chunk
        let incr_size = 100u32.to_ne_bytes().to_vec();
        conn.set_prop(win, target.xfer_prop, target.incr_atom, 32, incr_size);
        let sn = SelectionNotifyEvent {
            response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: 2,
            requestor: win,
            selection: target.xdnd_selection,
            target: target.gnome_copied_files,
            property: target.xfer_prop,
        };
        assert!(target.handle_selection_notify(&conn, win, &sn).is_none());
        assert!(target.is_incr_active());

        let pn = PropertyNotifyEvent {
            response_type: x11rb::protocol::xproto::PROPERTY_NOTIFY_EVENT,
            sequence: 0,
            window: win,
            atom: target.xfer_prop,
            time: 3,
            state: Property::NEW_VALUE,
        };
        conn.set_prop(
            win,
            target.xfer_prop,
            target.gnome_copied_files,
            8,
            b"cut\nfile:///tmp/part1".to_vec(),
        );
        assert!(target.handle_property_notify(&conn, win, &pn).is_none());

        conn.set_prop(
            win,
            target.xfer_prop,
            target.gnome_copied_files,
            8,
            b".txt\nfile:///tmp/part2.txt".to_vec(),
        );
        assert!(target.handle_property_notify(&conn, win, &pn).is_none());

        // Empty chunk completes INCR transfer and echoes XdndActionMove in XdndFinished
        conn.set_prop(win, target.xfer_prop, target.gnome_copied_files, 8, Vec::new());
        let dropped = target
            .handle_property_notify(&conn, win, &pn)
            .expect("INCR drop must complete on zero-length chunk");
        assert_eq!(
            dropped,
            vec![
                PathBuf::from("/tmp/part1.txt"),
                PathBuf::from("/tmp/part2.txt"),
            ]
        );
        assert!(!target.is_incr_active());
        let fin = conn.take_client_msgs();
        assert_eq!(fin.len(), 1);
        assert_eq!(fin[0].1.type_, target.xdnd_finished);
        assert_eq!(fin[0].1.data.as_data32()[1], 1);
        assert_eq!(fin[0].1.data.as_data32()[2], target.xdnd_action_move);
    }
}
