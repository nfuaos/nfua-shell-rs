//! Compile-time RAII X11 keyboard + pointer grab guards & full US + Ukrainian Cyrillic X11 keycode decoder.

use nfua_common_rs::xkb;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Allow, ConnectionExt, EventMask, GrabMode, GrabStatus, InputFocus, Window,
};
use x11rb::rust_connection::RustConnection;

pub const XK_BACKSPACE: u32 = 0xff08;
pub const XK_KP_ENTER: u32 = 0xff8d;

// ---------------------------------------------------------------------------
// Active Keyboard & Pointer Grab RAII Guards (Compile-time leak-proof!)
// ---------------------------------------------------------------------------

pub struct ActiveKeyboardGrab<'a> {
    conn: &'a RustConnection,
}

impl<'a> ActiveKeyboardGrab<'a> {
    /// Non-blocking attempt to acquire an active X11 keyboard grab and focus `win`.
    /// Callers retry on transient `AlreadyGrabbed` / `NotViewable` every 30 ms.
    pub fn try_acquire(conn: &'a RustConnection, win: Window) -> Result<Self, GrabStatus> {
        let status = conn
            .grab_keyboard(
                true,
                win,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.status)
            .unwrap_or(GrabStatus::NOT_VIEWABLE);
        if status == GrabStatus::SUCCESS {
            let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
            let _ = conn.flush();
            Ok(Self { conn })
        } else {
            Err(status)
        }
    }
}

impl Drop for ActiveKeyboardGrab<'_> {
    fn drop(&mut self) {
        let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        let _ = self
            .conn
            .allow_events(Allow::ASYNC_KEYBOARD, x11rb::CURRENT_TIME);
        let _ = self.conn.flush();
    }
}

pub struct ActivePointerGrab<'a> {
    conn: &'a RustConnection,
}

impl<'a> ActivePointerGrab<'a> {
    /// Non-blocking attempt to acquire an active X11 pointer grab (`owner_events = true`)
    /// so clicks outside the override-redirect popup dismiss it cleanly while clicks, hover,
    /// and HiDPI cursors inside the popup behave normally.
    pub fn try_acquire(conn: &'a RustConnection, win: Window) -> Result<Self, GrabStatus> {
        let mask = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        let status = conn
            .grab_pointer(
                true,
                win,
                mask,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.status)
            .unwrap_or(GrabStatus::NOT_VIEWABLE);
        if status == GrabStatus::SUCCESS {
            let _ = conn.flush();
            Ok(Self { conn })
        } else {
            Err(status)
        }
    }
}

impl Drop for ActivePointerGrab<'_> {
    fn drop(&mut self) {
        let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
        let _ = self
            .conn
            .allow_events(Allow::ASYNC_POINTER, x11rb::CURRENT_TIME);
        let _ = self.conn.flush();
    }
}

/// Combined compile-time RAII keyboard + pointer grab guard.
/// Both grabs are acquired independently (retrying transient `AlreadyGrabbed` every 30 ms)
/// and are guaranteed to ungrab on `release_all()` or `Drop` (even on early return or panic).
#[derive(Default)]
pub struct ActiveInputGrab<'a> {
    keyboard: Option<ActiveKeyboardGrab<'a>>,
    pointer: Option<ActivePointerGrab<'a>>,
}

impl<'a> ActiveInputGrab<'a> {
    pub fn is_complete(&self) -> bool {
        self.keyboard.is_some() && self.pointer.is_some()
    }

    pub fn has_any(&self) -> bool {
        self.keyboard.is_some() || self.pointer.is_some()
    }

    pub fn ensure(&mut self, conn: &'a RustConnection, win: Window) -> bool {
        if self.keyboard.is_none() {
            if let Ok(g) = ActiveKeyboardGrab::try_acquire(conn, win) {
                self.keyboard = Some(g);
            }
        }
        if self.pointer.is_none() {
            if let Ok(g) = ActivePointerGrab::try_acquire(conn, win) {
                self.pointer = Some(g);
            }
        }
        self.is_complete()
    }

    pub fn release_all(&mut self) {
        self.pointer = None;
        self.keyboard = None;
    }
}

// ---------------------------------------------------------------------------
// Layout-aware text decoding (shared `nfua_common_rs::xkb` tables)
// ---------------------------------------------------------------------------

/// Typed-text keymap: every XKB group of the core mapping + the live AltGr modifier mask.
/// Decoding goes through `nfua_common_rs::xkb`, so Ukrainian (incl. AltGr+г → ґ), Caps Lock and
/// group fallback follow the same rules as every other NFUA OS text field.
pub struct KeyboardLayoutMap {
    map: xkb::CoreKeymap,
    level3_mask: u16,
}

impl KeyboardLayoutMap {
    pub fn from_connection(conn: &RustConnection) -> Self {
        let map = xkb::CoreKeymap::from_connection(conn);
        let level3_mask = xkb::level3_mask(conn, &map);
        Self { map, level3_mask }
    }

    #[cfg(test)]
    pub fn from_parts(map: xkb::CoreKeymap, level3_mask: u16) -> Self {
        Self { map, level3_mask }
    }

    pub fn reload(&mut self, conn: &RustConnection) {
        *self = Self::from_connection(conn);
    }

    /// Resolve a `KeyPress` `(detail, state)` to a printable `char` (US Latin + Ukrainian).
    pub fn decode_char(&self, detail: u8, state: u16) -> Option<char> {
        if self.map.is_empty() {
            return None;
        }
        xkb::keysym_to_char(self.map.lookup_with_level3(detail, state, self.level3_mask))
    }
}
