//! XDND v5 protocol atoms, hover-to-raise spring state machine, and `.desktop` drop parser.
//!
//! Enables daily-workflow drag-over on the taskbar:
//! 1. Drag a file/image/text over a running app button for ~400 ms -> raises & activates that
//!    window (or opens the hover preview for multi-window groups).
//! 2. Drag over a card inside the hover preview popup -> raises & activates that exact window.
//! 3. Drag over the Show Desktop peek strip for ~500 ms -> shows Desktop so user can drop there.
//! 4. Drop a `.desktop` file onto the taskbar -> pins that app to `tasks.pinned`!

use std::path::Path;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageData, ClientMessageEvent, ConnectionExt, EventMask, PropMode,
    Window,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

pub struct XdndAtoms {
    pub aware: Atom,
    pub enter: Atom,
    pub position: Atom,
    pub status: Atom,
    pub leave: Atom,
    pub drop_msg: Atom,
    pub finished: Atom,
    pub selection: Atom,
    pub type_list: Atom,
    pub action_copy: Atom,
    pub uri_list: Atom,
    pub prop_dest: Atom,
}

impl XdndAtoms {
    pub fn intern(conn: &RustConnection) -> Result<Self, String> {
        let get = |name: &str| -> Result<Atom, String> {
            conn.intern_atom(false, name.as_bytes())
                .map_err(|e| format!("intern {name}: {e}"))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("intern reply {name}: {e}"))
        };
        Ok(Self {
            aware: get("XdndAware")?,
            enter: get("XdndEnter")?,
            position: get("XdndPosition")?,
            status: get("XdndStatus")?,
            leave: get("XdndLeave")?,
            drop_msg: get("XdndDrop")?,
            finished: get("XdndFinished")?,
            selection: get("XdndSelection")?,
            type_list: get("XdndTypeList")?,
            action_copy: get("XdndActionCopy")?,
            uri_list: get("text/uri-list")?,
            prop_dest: get("NFUA_TASKBAR_XDND_DATA")?,
        })
    }

    /// Advertise `XdndAware` version 5 on `win`.
    pub fn advertise(&self, conn: &RustConnection, win: Window) {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            self.aware,
            AtomEnum::ATOM,
            &[5u32],
        );
    }

    pub fn send_status(
        &self,
        conn: &RustConnection,
        source: Window,
        target: Window,
        accept: bool,
        action: Atom,
    ) {
        // Bit 0: accept drop; Bit 1: send XdndPosition continuously
        let flags = if accept { 0x3u32 } else { 0x2u32 };
        let ev = ClientMessageEvent {
            response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: source,
            type_: self.status,
            data: ClientMessageData::from([target, flags, 0, 0, if accept { action } else { 0 }]),
        };
        let _ = conn.send_event(false, source, EventMask::NO_EVENT, ev);
        let _ = conn.flush();
    }

    pub fn send_finished(
        &self,
        conn: &RustConnection,
        source: Window,
        target: Window,
        accepted: bool,
        action: Atom,
    ) {
        let flags = if accepted { 1u32 } else { 0u32 };
        let ev = ClientMessageEvent {
            response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: source,
            type_: self.finished,
            data: ClientMessageData::from([target, flags, if accepted { action } else { 0 }, 0, 0]),
        };
        let _ = conn.send_event(false, source, EventMask::NO_EVENT, ev);
        let _ = conn.flush();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XdndTarget {
    None,
    TaskButton(usize),
    PreviewCard(Window),
    Peek,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XdndAction {
    SpringTask(usize),
    ActivateWindow(Window),
    ShowDesktop,
}

/// Pure, deterministic XDND hover-to-raise spring state machine.
#[derive(Debug, Clone)]
pub struct XdndHoverState {
    pub source_win: Window,
    pub has_uri_list: bool,
    pub target: XdndTarget,
    pub entered_at: Option<Instant>,
    pub fired: bool,
    pub spring_ms: u64,
    pub peek_ms: u64,
}

impl XdndHoverState {
    pub fn new(spring_ms: u64) -> Self {
        Self {
            source_win: 0,
            has_uri_list: false,
            target: XdndTarget::None,
            entered_at: None,
            fired: false,
            spring_ms: spring_ms.max(50),
            peek_ms: 500,
        }
    }

    #[allow(dead_code)]
    pub fn is_active(&self) -> bool {
        self.source_win != 0
    }

    pub fn on_enter(&mut self, source: Window, has_uri_list: bool) {
        self.source_win = source;
        self.has_uri_list = has_uri_list;
        self.target = XdndTarget::None;
        self.entered_at = None;
        self.fired = false;
    }

    pub fn on_position(&mut self, source: Window, target: XdndTarget, now: Instant) {
        self.source_win = source;
        if target != self.target {
            self.target = target;
            self.entered_at = if target == XdndTarget::None {
                None
            } else {
                Some(now)
            };
            self.fired = false;
        }
    }

    pub fn on_leave(&mut self) {
        self.source_win = 0;
        self.has_uri_list = false;
        self.target = XdndTarget::None;
        self.entered_at = None;
        self.fired = false;
    }

    /// Returns `Some(action)` once when the dwell threshold has elapsed on the current target.
    pub fn poll_due(&mut self, now: Instant) -> Option<XdndAction> {
        if self.fired || self.target == XdndTarget::None {
            return None;
        }
        let since = self.entered_at?;
        let need = match self.target {
            XdndTarget::Peek => Duration::from_millis(self.peek_ms),
            XdndTarget::TaskButton(_) | XdndTarget::PreviewCard(_) => {
                Duration::from_millis(self.spring_ms)
            }
            XdndTarget::None => return None,
        };
        if now.duration_since(since) >= need {
            self.fired = true;
            match self.target {
                XdndTarget::TaskButton(idx) => Some(XdndAction::SpringTask(idx)),
                XdndTarget::PreviewCard(w) => Some(XdndAction::ActivateWindow(w)),
                XdndTarget::Peek => Some(XdndAction::ShowDesktop),
                XdndTarget::None => None,
            }
        } else {
            None
        }
    }

    pub fn has_pending_timer(&self) -> bool {
        !self.fired && self.entered_at.is_some() && self.target != XdndTarget::None
    }
}

/// Parse `text/uri-list` payload and extract pin-able `.desktop` app IDs.
pub fn parse_desktop_pins_from_uri_list(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let path_str = t.strip_prefix("file://").unwrap_or(t);
        let decoded = percent_decode(path_str);
        if decoded.ends_with(".desktop") {
            if let Some(stem) = Path::new(&decoded)
                .file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.trim().to_lowercase())
            {
                if !stem.is_empty() && !out.contains(&stem) {
                    out.push(stem);
                }
            }
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
